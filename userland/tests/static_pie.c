static const char text[] = "PASS: static PIE relative relocation\n";
static const char * volatile text_pointer = text;

__attribute__((naked, noreturn)) void _start(void) {
    __asm__ volatile(
        "mov $1, %rax\n"
        "mov $1, %rdi\n"
        "mov text_pointer(%rip), %rsi\n"
        "mov $37, %rdx\n"
        "syscall\n"
        "mov $60, %rax\n"
        "xor %rdi, %rdi\n"
        "syscall\n"
        "ud2\n");
}
