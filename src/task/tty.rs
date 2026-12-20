#![allow(dead_code)]

//! The console TTY: termios, a Linux-style line discipline and job-control
//! signals.
//!
//! One kernel thread (`ttyd`) is the only reader of the input devices. It
//! feeds every byte through the line discipline, which handles echo, erase /
//! kill / word-erase, EOF, ISIG (Ctrl-C, Ctrl-\, Ctrl-Z become signals for the
//! foreground process group) and the canonical / raw split. `read(2)` on the
//! console then just takes finished data from the TTY (sleeping while there is
//! none), honouring VMIN / VTIME in raw mode.
//!
//! The console is the controlling terminal of the session of the first user
//! process until someone calls `TIOCSCTTY`. Until a foreground group is set
//! (`tcsetpgrp`), the first process's group is the foreground group.
//!
//! Not implemented yet: SIGTTIN / SIGTTOU, stop/continue, output processing
//! (the console already treats `\n` as CR+LF), parity and baud settings.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::fmt::Write;

use crate::sync::IrqMutex;
use crate::{pit, process, scheduler, signal, vmm};

// ---- termios constants (Linux x86_64 values) ----

const NCCS: usize = 19;
pub const TERMIOS_SIZE: usize = 36;

// c_iflag
const ISTRIP: u32 = 0x0020;
const INLCR: u32 = 0x0040;
const IGNCR: u32 = 0x0080;
const ICRNL: u32 = 0x0100;
const IXON: u32 = 0x0400;

// c_lflag
const ISIG: u32 = 0x0001;
const ICANON: u32 = 0x0002;
const ECHO: u32 = 0x0008;
const ECHOE: u32 = 0x0010;
const ECHOK: u32 = 0x0020;
const ECHONL: u32 = 0x0040;
const NOFLSH: u32 = 0x0080;
const ECHOCTL: u32 = 0x0200;
const ECHOKE: u32 = 0x0800;
const IEXTEN: u32 = 0x8000;

// c_cc indices
const VINTR: usize = 0;
const VQUIT: usize = 1;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;
const VTIME: usize = 5;
const VMIN: usize = 6;
const VSTART: usize = 8;
const VSTOP: usize = 9;
const VSUSP: usize = 10;
const VEOL: usize = 11;
const VREPRINT: usize = 12;
const VWERASE: usize = 14;
const VLNEXT: usize = 15;
const VEOL2: usize = 16;

// ioctl requests
const TCGETS: u64 = 0x5401;
const TCSETS: u64 = 0x5402;
const TCSETSW: u64 = 0x5403;
const TCSETSF: u64 = 0x5404;
const TCSBRK: u64 = 0x5409;
const TCXONC: u64 = 0x540A;
const TCFLSH: u64 = 0x540B;
const TIOCSCTTY: u64 = 0x540E;
const TIOCGPGRP: u64 = 0x540F;
const TIOCSPGRP: u64 = 0x5410;
const TIOCOUTQ: u64 = 0x5411;
const TIOCGWINSZ: u64 = 0x5413;
const TIOCSWINSZ: u64 = 0x5414;
const FIONREAD: u64 = 0x541B;
const TIOCNOTTY: u64 = 0x5422;
const TIOCGSID: u64 = 0x5429;

const SIGINT: u64 = 2;
const SIGQUIT: u64 = 3;
const SIGTSTP: u64 = 20;
const SIGWINCH: u64 = 28;

const EPERM: i64 = 1;
const EINTR: i64 = 4;
const EFAULT: i64 = 14;
const EINVAL: i64 = 22;
const ENOTTY: i64 = 25;

/// Longest canonical line, as on Linux.
const MAX_CANON: usize = 4096;
const MAX_RAW: usize = 8192;
const MAX_LINES: usize = 256;

const fn errno(e: i64) -> u64 {
    (-e) as u64
}

#[derive(Clone, Copy)]
pub struct Termios {
    pub iflag: u32,
    pub oflag: u32,
    pub cflag: u32,
    pub lflag: u32,
    pub line: u8,
    pub cc: [u8; NCCS],
}

impl Termios {
    /// Linux defaults: ICRNL|IXON, OPOST|ONLCR, CS8|CREAD|B38400, and a
    /// canonical, echoing, signal-generating line discipline.
    const fn initial() -> Termios {
        let mut cc = [0u8; NCCS];
        cc[VINTR] = 0x03;
        cc[VQUIT] = 0x1C;
        cc[VERASE] = 0x7F;
        cc[VKILL] = 0x15;
        cc[VEOF] = 0x04;
        cc[VTIME] = 0;
        cc[VMIN] = 1;
        cc[VSTART] = 0x11;
        cc[VSTOP] = 0x13;
        cc[VSUSP] = 0x1A;
        cc[VREPRINT] = 0x12;
        cc[VWERASE] = 0x17;
        cc[VLNEXT] = 0x16;
        Termios {
            iflag: ICRNL | IXON,
            oflag: 0x0005,
            cflag: 0x00BF,
            lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
            line: 0,
            cc,
        }
    }

    fn to_bytes(&self) -> [u8; TERMIOS_SIZE] {
        let mut b = [0u8; TERMIOS_SIZE];
        b[0..4].copy_from_slice(&self.iflag.to_le_bytes());
        b[4..8].copy_from_slice(&self.oflag.to_le_bytes());
        b[8..12].copy_from_slice(&self.cflag.to_le_bytes());
        b[12..16].copy_from_slice(&self.lflag.to_le_bytes());
        b[16] = self.line;
        b[17..36].copy_from_slice(&self.cc);
        b
    }

    fn from_bytes(b: &[u8; TERMIOS_SIZE]) -> Termios {
        let word = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let mut cc = [0u8; NCCS];
        cc.copy_from_slice(&b[17..36]);
        Termios {
            iflag: word(0),
            oflag: word(4),
            cflag: word(8),
            lflag: word(12),
            line: b[16],
            cc,
        }
    }
}

struct Tty {
    termios: Termios,
    /// Canonical mode: finished lines waiting for `read`. A line ends with
    /// `\n` (or the EOL characters); an *empty* entry is an end-of-file mark.
    lines: VecDeque<Vec<u8>>,
    /// Canonical mode: the line currently being edited.
    line: Vec<u8>,
    /// Non-canonical mode: bytes ready for `read`.
    raw: VecDeque<u8>,
    /// Foreground process group (0 = not set: the first process's group).
    fg_pgid: u64,
    /// Controlling session (0 = the first process's session).
    session: u64,
    /// The next byte is quoted literally (VLNEXT, Ctrl-V).
    lnext: bool,
    /// (rows, cols) set with TIOCSWINSZ; otherwise the console's size.
    winsize: Option<(u16, u16)>,
}

static TTY: IrqMutex<Tty> = IrqMutex::new(Tty::new());

impl Tty {
    const fn new() -> Tty {
        Tty {
            termios: Termios::initial(),
            lines: VecDeque::new(),
            line: Vec::new(),
            raw: VecDeque::new(),
            fg_pgid: 0,
            session: 0,
            lnext: false,
            winsize: None,
        }
    }

    /// Is `c` the (enabled) special character `index`?
    fn is(&self, index: usize, c: u8) -> bool {
        let special = self.termios.cc[index];
        special != 0 && special == c
    }

    fn flush_input(&mut self) {
        self.lines.clear();
        self.line.clear();
        self.raw.clear();
    }

    // ---- echo helpers ----

    fn is_echoed_as_caret(&self, c: u8) -> bool {
        self.termios.lflag & ECHOCTL != 0 && ((c < 0x20 && c != b'\n' && c != b'\t') || c == 0x7F)
    }

    /// Echoes `c` the way a terminal shows it (control characters as `^X`).
    fn emit(&self, c: u8, echo: &mut Vec<u8>) {
        if self.is_echoed_as_caret(c) {
            echo.push(b'^');
            echo.push(if c == 0x7F { b'?' } else { c ^ 0x40 });
        } else {
            echo.push(c);
        }
    }

    fn echo_byte(&self, c: u8, echo: &mut Vec<u8>) {
        if self.termios.lflag & ECHO != 0 {
            self.emit(c, echo);
        }
    }

    /// Visually removes one echoed character.
    fn erase_visual(&self, c: u8, echo: &mut Vec<u8>) {
        if self.termios.lflag & ECHO == 0 {
            return;
        }
        let width = if self.is_echoed_as_caret(c) { 2 } else { 1 };
        for _ in 0..width {
            echo.extend_from_slice(b"\x08 \x08");
        }
    }

    fn erase_echo(&self, removed: u8, echo: &mut Vec<u8>) {
        if self.termios.lflag & ECHOE != 0 {
            self.erase_visual(removed, echo);
        } else if self.termios.lflag & ECHO != 0 {
            self.emit(self.termios.cc[VERASE], echo);
        }
    }

    // ---- input ----

    /// Runs one received byte through the line discipline. Echo output and a
    /// signal to raise (if any) are returned to the caller, which sends them
    /// after the TTY lock is released.
    fn input_byte(&mut self, byte: u8, echo: &mut Vec<u8>, signal: &mut Option<u64>) {
        let t = self.termios;
        let mut c = byte;
        if t.iflag & ISTRIP != 0 {
            c &= 0x7F;
        }

        if self.lnext {
            self.lnext = false;
            self.store(c, echo);
            return;
        }

        if c == b'\r' {
            if t.iflag & IGNCR != 0 {
                return;
            }
            if t.iflag & ICRNL != 0 {
                c = b'\n';
            }
        } else if c == b'\n' && t.iflag & INLCR != 0 {
            c = b'\r';
        }

        if t.lflag & ISIG != 0 {
            let sig = if self.is(VINTR, c) {
                Some(SIGINT)
            } else if self.is(VQUIT, c) {
                Some(SIGQUIT)
            } else if self.is(VSUSP, c) {
                Some(SIGTSTP)
            } else {
                None
            };
            if let Some(sig) = sig {
                self.echo_byte(c, echo);
                if t.lflag & NOFLSH == 0 {
                    self.flush_input();
                }
                *signal = Some(sig);
                return;
            }
        }

        // Software flow control is accepted but not implemented: swallow the keys.
        if t.iflag & IXON != 0 && (self.is(VSTART, c) || self.is(VSTOP, c)) {
            return;
        }

        if t.lflag & IEXTEN != 0 && self.is(VLNEXT, c) {
            self.lnext = true;
            if t.lflag & ECHO != 0 {
                echo.extend_from_slice(b"^\x08");
            }
            return;
        }

        if t.lflag & ICANON != 0 {
            self.canonical(c, echo);
        } else {
            self.store(c, echo);
        }
    }

    /// Stores `c` as ordinary data (no special-character handling).
    fn store(&mut self, c: u8, echo: &mut Vec<u8>) {
        if self.termios.lflag & ICANON != 0 {
            if self.line.len() < MAX_CANON - 1 {
                self.line.push(c);
                self.echo_byte(c, echo);
            }
        } else {
            if self.raw.len() < MAX_RAW {
                self.raw.push_back(c);
            }
            self.echo_byte(c, echo);
        }
    }

    fn finish_line(&mut self) {
        let line = core::mem::take(&mut self.line);
        if self.lines.len() < MAX_LINES {
            self.lines.push_back(line);
        }
    }

    fn canonical(&mut self, c: u8, echo: &mut Vec<u8>) {
        let t = self.termios;

        // Ctrl-H is accepted as erase too: many keyboards send it for Backspace.
        if self.is(VERASE, c) || c == 0x08 {
            if let Some(removed) = self.line.pop() {
                self.erase_echo(removed, echo);
            }
            return;
        }

        if t.lflag & IEXTEN != 0 && self.is(VWERASE, c) {
            while let Some(&last) = self.line.last() {
                if last != b' ' && last != b'\t' {
                    break;
                }
                self.line.pop();
                self.erase_echo(last, echo);
            }
            while let Some(&last) = self.line.last() {
                if last == b' ' || last == b'\t' {
                    break;
                }
                self.line.pop();
                self.erase_echo(last, echo);
            }
            return;
        }

        if self.is(VKILL, c) {
            let line = core::mem::take(&mut self.line);
            if t.lflag & ECHO != 0 {
                if t.lflag & ECHOKE != 0 {
                    for &ch in line.iter().rev() {
                        self.erase_visual(ch, echo);
                    }
                } else {
                    self.emit(c, echo);
                    if t.lflag & ECHOK != 0 {
                        echo.push(b'\n');
                    }
                }
            }
            return;
        }

        if t.lflag & IEXTEN != 0 && self.is(VREPRINT, c) {
            if t.lflag & ECHO != 0 {
                self.emit(c, echo);
                echo.push(b'\n');
                for &ch in self.line.iter() {
                    self.emit(ch, echo);
                }
            }
            return;
        }

        if self.is(VEOF, c) {
            // Hand over what has been typed; an empty line is end-of-file.
            self.finish_line();
            return;
        }

        if c == b'\n' || self.is(VEOL, c) || (t.lflag & IEXTEN != 0 && self.is(VEOL2, c)) {
            if self.line.len() < MAX_CANON {
                self.line.push(c);
            }
            if c == b'\n' {
                if t.lflag & (ECHO | ECHONL) != 0 {
                    echo.push(b'\n');
                }
            } else {
                self.echo_byte(c, echo);
            }
            self.finish_line();
            return;
        }

        self.store(c, echo);
    }

    /// Bytes `read` could return right now without waiting.
    fn available(&self) -> usize {
        if self.termios.lflag & ICANON != 0 {
            self.lines.front().map(|l| l.len()).unwrap_or(0)
        } else {
            self.raw.len()
        }
    }

    fn readable(&self) -> bool {
        if self.termios.lflag & ICANON != 0 {
            !self.lines.is_empty()
        } else {
            !self.raw.is_empty()
        }
    }

    /// Applies new termios settings, moving pending input between the
    /// canonical and raw queues when ICANON changes.
    fn set_termios(&mut self, new: Termios, flush: bool) {
        let was_canonical = self.termios.lflag & ICANON != 0;
        let now_canonical = new.lflag & ICANON != 0;
        self.termios = new;
        if flush {
            self.flush_input();
            return;
        }
        if was_canonical && !now_canonical {
            let lines: Vec<Vec<u8>> = self.lines.drain(..).collect();
            for line in lines {
                self.raw.extend(line);
            }
            let partial = core::mem::take(&mut self.line);
            self.raw.extend(partial);
        } else if !was_canonical && now_canonical {
            let bytes: Vec<u8> = self.raw.drain(..).collect();
            for b in bytes {
                self.line.push(b);
                if b == b'\n' {
                    self.finish_line();
                }
            }
        }
    }
}

// ---------------------------------------------------------------- input path

fn console_write(bytes: &[u8]) {
    let text = alloc::string::String::from_utf8_lossy(bytes);
    {
        let mut serial = crate::serial::SERIAL1.lock();
        let _ = serial.write_str(&text);
    }
    if let Some(console) = crate::console::CONSOLE.lock().as_mut() {
        let _ = console.write_str(&text);
    }
}

fn device_byte() -> Option<u8> {
    crate::drivers::usb::xhci::poll();
    crate::drivers::ps2::try_read_byte()
        .or_else(crate::drivers::usb::xhci::try_read_byte)
        .or_else(|| crate::serial::SERIAL1.lock().try_read_byte())
}

/// Feeds one input byte to the line discipline (called by `ttyd`).
pub fn receive(byte: u8) {
    let mut echo = Vec::new();
    let mut raise = None;
    {
        let mut tty = TTY.lock();
        tty.input_byte(byte, &mut echo, &mut raise);
    }
    if !echo.is_empty() {
        console_write(&echo);
    }
    if let Some(sig) = raise {
        signal_foreground(sig);
    }
}

/// Process group that receives terminal-generated signals.
pub fn foreground_pgid() -> u64 {
    let fg = TTY.lock().fg_pgid;
    if fg != 0 && !process::group_members(fg).is_empty() {
        return fg;
    }
    process::pgid(process::init_pid()).unwrap_or(0)
}

fn controlling_session() -> u64 {
    let session = TTY.lock().session;
    if session != 0 {
        return session;
    }
    process::sid(process::init_pid()).unwrap_or(0)
}

fn signal_foreground(sig: u64) {
    let pgid = foreground_pgid();
    if pgid != 0 {
        // kill(-pgid, sig)
        let _ = signal::sys_kill((-(pgid as i64)) as u64, sig);
    }
}

/// Called after the display mode changed: forget any cached window size (so
/// TIOCGWINSZ reports the new console geometry) and tell the foreground group.
pub fn display_resized() {
    {
        TTY.lock().winsize = None;
    }
    signal_foreground(SIGWINCH);
}

fn daemon() {
    loop {
        let mut busy = false;
        for _ in 0..256 {
            match device_byte() {
                Some(byte) => {
                    receive(byte);
                    busy = true;
                }
                None => break,
            }
        }
        if busy {
            scheduler::yield_now();
        } else {
            scheduler::sleep_ms(1);
        }
    }
}

pub fn init() {
    if scheduler::spawn("ttyd", daemon).is_none() {
        crate::log_fail!("TTY", "Init", "Could not start the TTY input thread");
        return;
    }
    crate::log_ok!(
        "TTY",
        "Init",
        "Console TTY online (termios, line discipline, Ctrl-C/Ctrl-\\/Ctrl-Z to the foreground group)"
    );
}

// ---------------------------------------------------------------------- read

/// True if `read` would return without waiting (used by poll/select).
pub fn readable() -> bool {
    TTY.lock().readable()
}

/// Bytes available to read now (FIONREAD).
pub fn input_available() -> usize {
    TTY.lock().available()
}

/// `read(2)` on the console. Canonical mode returns one line (or the rest of
/// one); raw mode follows VMIN / VTIME. Sleeps while waiting, so signals can
/// kill the reader or interrupt it with `EINTR`.
pub fn read(max: usize) -> Result<Vec<u8>, i64> {
    let mut data: Vec<u8> = Vec::new();
    let start = pit::uptime_ms();
    let mut last_byte = start;
    loop {
        {
            let mut tty = TTY.lock();
            if tty.termios.lflag & ICANON != 0 {
                match tty.lines.front().map(|l| l.len()) {
                    Some(0) => {
                        tty.lines.pop_front();
                        return Ok(Vec::new()); // end of file
                    }
                    Some(len) => {
                        let take = len.min(max);
                        let out: Vec<u8>;
                        let finished;
                        {
                            let line = tty.lines.front_mut().unwrap();
                            out = line.drain(..take).collect();
                            finished = line.is_empty();
                        }
                        if finished {
                            tty.lines.pop_front();
                        }
                        return Ok(out);
                    }
                    None => {}
                }
            } else {
                let vmin = tty.termios.cc[VMIN] as usize;
                let vtime_ms = tty.termios.cc[VTIME] as u64 * 100;
                let now = pit::uptime_ms();
                while data.len() < max {
                    match tty.raw.pop_front() {
                        Some(b) => {
                            data.push(b);
                            last_byte = now;
                        }
                        None => break,
                    }
                }
                let done = if data.len() >= max {
                    true
                } else if vmin == 0 && vtime_ms == 0 {
                    true
                } else if vmin == 0 {
                    !data.is_empty() || now.saturating_sub(start) >= vtime_ms
                } else if vtime_ms == 0 {
                    data.len() >= vmin
                } else {
                    data.len() >= vmin
                        || (!data.is_empty() && now.saturating_sub(last_byte) >= vtime_ms)
                };
                if done {
                    return Ok(data);
                }
            }
        }
        if signal::interrupted() {
            return if data.is_empty() { Err(EINTR) } else { Ok(data) };
        }
        scheduler::sleep_ms(1);
    }
}

// --------------------------------------------------------------------- ioctl

fn put(arg: u64, bytes: &[u8]) -> u64 {
    if vmm::copy_to_user(arg, bytes) {
        0
    } else {
        errno(EFAULT)
    }
}

/// Terminal ioctls for the console (called for stdin/stdout/stderr/console fds).
pub fn ioctl(pid: u64, request: u64, arg: u64) -> u64 {
    match request {
        TCGETS => {
            let bytes = TTY.lock().termios.to_bytes();
            put(arg, &bytes)
        }
        TCSETS | TCSETSW | TCSETSF => {
            let mut raw = [0u8; TERMIOS_SIZE];
            if !vmm::copy_from_user(&mut raw, arg) {
                return errno(EFAULT);
            }
            TTY.lock().set_termios(Termios::from_bytes(&raw), request == TCSETSF);
            0
        }
        TCFLSH => {
            // 0 = input, 1 = output (nothing is queued), 2 = both.
            match arg {
                0 | 2 => {
                    TTY.lock().flush_input();
                    0
                }
                1 => 0,
                _ => errno(EINVAL),
            }
        }
        TCSBRK | TCXONC => 0,
        TIOCOUTQ => put(arg, &0u32.to_le_bytes()),
        FIONREAD => put(arg, &(input_available() as u32).to_le_bytes()),
        TIOCGWINSZ => {
            let size = TTY.lock().winsize;
            let (rows, cols) = match size {
                Some(size) => size,
                None => crate::console::CONSOLE
                    .lock()
                    .as_ref()
                    .map(|c| (c.rows() as u16, c.cols() as u16))
                    .unwrap_or((25, 80)),
            };
            let mut w = [0u8; 8];
            w[0..2].copy_from_slice(&rows.to_le_bytes());
            w[2..4].copy_from_slice(&cols.to_le_bytes());
            put(arg, &w)
        }
        TIOCSWINSZ => {
            let mut w = [0u8; 8];
            if !vmm::copy_from_user(&mut w, arg) {
                return errno(EFAULT);
            }
            let rows = u16::from_le_bytes([w[0], w[1]]);
            let cols = u16::from_le_bytes([w[2], w[3]]);
            TTY.lock().winsize = Some((rows, cols));
            signal_foreground(SIGWINCH);
            0
        }
        TIOCGPGRP => put(arg, &(foreground_pgid() as u32).to_le_bytes()),
        TIOCSPGRP => {
            let mut raw = [0u8; 4];
            if !vmm::copy_from_user(&mut raw, arg) {
                return errno(EFAULT);
            }
            let group = u32::from_le_bytes(raw) as u64;
            if group == 0 || process::group_members(group).is_empty() {
                return errno(EINVAL);
            }
            TTY.lock().fg_pgid = group;
            0
        }
        TIOCGSID => put(arg, &(controlling_session() as u32).to_le_bytes()),
        TIOCSCTTY => {
            // Only a session leader can take the terminal.
            if process::sid(pid) != Some(pid) {
                return errno(EPERM);
            }
            let group = process::pgid(pid).unwrap_or(pid);
            let mut tty = TTY.lock();
            tty.session = pid;
            tty.fg_pgid = group;
            0
        }
        TIOCNOTTY => 0,
        _ => errno(ENOTTY),
    }
}

// ------------------------------------------------------------------ self test

/// Feeds synthetic bytes through a private TTY and checks the line discipline.
pub fn self_test() {
    fn feed(tty: &mut Tty, bytes: &[u8]) -> (Vec<u8>, Option<u64>) {
        let mut echo = Vec::new();
        let mut sig = None;
        for &b in bytes {
            tty.input_byte(b, &mut echo, &mut sig);
        }
        (echo, sig)
    }

    let mut tty = Tty::new();

    // Canonical: erase, word-erase, kill and Enter (CR -> NL).
    feed(&mut tty, b"abx\x7Fc\r");
    let edited = tty.lines.pop_front() == Some(b"abc\n".to_vec());
    feed(&mut tty, b"foo bar\x17baz\r");
    let word_erase = tty.lines.pop_front() == Some(b"foo baz\n".to_vec());
    feed(&mut tty, b"junk\x15ok\r");
    let kill = tty.lines.pop_front() == Some(b"ok\n".to_vec());

    // Ctrl-D: partial line, then a real end-of-file mark.
    feed(&mut tty, b"hi\x04\x04");
    let eof = tty.lines.pop_front() == Some(b"hi".to_vec()) && tty.lines.pop_front() == Some(Vec::new());

    // Ctrl-C raises SIGINT, drops pending input and echoes ^C.
    feed(&mut tty, b"unsent");
    let (echo, sig) = feed(&mut tty, &[0x03]);
    let interrupt = sig == Some(SIGINT) && tty.line.is_empty() && echo == b"^C";

    // Raw mode: bytes are available at once, signals still work, echo off.
    let mut raw = Termios::initial();
    raw.lflag &= !(ICANON | ECHO);
    tty.set_termios(raw, false);
    let (echo, _) = feed(&mut tty, b"a\x1B[A");
    let raw_mode = tty.raw.len() == 4 && echo.is_empty() && tty.readable();
    tty.flush_input();

    // Switching back to canonical mode turns typeahead into lines.
    feed(&mut tty, b"ls\n");
    tty.set_termios(Termios::initial(), false);
    let regroup = tty.lines.pop_front() == Some(b"ls\n".to_vec());

    if edited && word_erase && kill && eof && interrupt && raw_mode && regroup {
        crate::log_ok!("TTY", "SelfTest", "Line discipline verified (erase/werase/kill, EOF, ISIG, raw and canonical switching)");
    } else {
        crate::log_fail!(
            "TTY",
            "SelfTest",
            "edit={} werase={} kill={} eof={} intr={} raw={} regroup={}",
            edited, word_erase, kill, eof, interrupt, raw_mode, regroup
        );
    }
}