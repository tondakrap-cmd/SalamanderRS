# The PDF reader calls hypot and hypotf. Linked on a system with glibc 2.35 or newer they would
# need that version, and AlmaLinux 9 has 2.34. The linker (--wrap in build.rs) sends the calls
# here, and these go to the older variants that every glibc for x86-64 has.
    .symver old_hypot, hypot@GLIBC_2.2.5
    .symver old_hypotf, hypotf@GLIBC_2.2.5
    .text
    .globl __wrap_hypot
    .hidden __wrap_hypot
    .type __wrap_hypot, @function
__wrap_hypot:
    jmp old_hypot@PLT
    .size __wrap_hypot, . - __wrap_hypot

    .globl __wrap_hypotf
    .hidden __wrap_hypotf
    .type __wrap_hypotf, @function
__wrap_hypotf:
    jmp old_hypotf@PLT
    .size __wrap_hypotf, . - __wrap_hypotf

    .section .note.GNU-stack, "", @progbits
