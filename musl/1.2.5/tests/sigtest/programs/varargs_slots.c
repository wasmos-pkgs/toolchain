/* ABI 2.2: every variadic argument takes an 8-byte slot, and an integer narrower than 64 bits
 * is sign-extended in it, as an LP64 register holds it. So a callee may read an int as a long,
 * as C code written for 64-bit Linux does, and arguments after it are where it expects them.
 * va_arg of each type still reads the value it was given, a long double after an int
 * included, and the buffer is laid out in 8-byte steps. */
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>

/* Reads every argument as a long. */
__attribute__((noinline)) static long sum_as_long(int n, ...)
{
	va_list ap;
	long s = 0;
	va_start(ap, n);
	for (int i = 0; i < n; i++)
		s = s * 1000 + va_arg(ap, long);
	va_end(ap);
	return s;
}

/* Reads each argument as its own type, and where it lies relative to the first. */
__attribute__((noinline)) static void mixed(int n, ...)
{
	va_list ap;
	va_start(ap, n);
	uintptr_t base = (uintptr_t)ap;
	int i = va_arg(ap, int);
	unsigned u = va_arg(ap, unsigned);
	uintptr_t at_ld = (uintptr_t)ap;
	long double ld = va_arg(ap, long double);
	short sh = (short)va_arg(ap, int);
	double d = va_arg(ap, double);
	const char *s = va_arg(ap, const char *);
	uintptr_t end = (uintptr_t)ap;
	va_end(ap);
	printf("mixed %d %u %.1Lf %d %.2f %s\n", i, u, ld, sh, d, s);
	printf("long double at %lu, end at %lu\n", (unsigned long)(at_ld - base),
	       (unsigned long)(end - base));
}

int main(void)
{
	int a = 1, b = -2, c = 3;
	unsigned big = 0x80000000u;
	printf("as long %ld\n", sum_as_long(3, a, b, c));
	printf("negative %ld\n", sum_as_long(1, -7));
	/* An unsigned int is sign-extended too, as on riscv64: read as a long, it comes back
	 * negative; read as an unsigned, it is unchanged. */
	printf("unsigned as long %ld\n", sum_as_long(1, big));
	mixed(6, -5, big, 2.5L, (short)-3, 0.25, "end");
	return 0;
}
