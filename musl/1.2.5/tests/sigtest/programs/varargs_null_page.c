/* Empty variadic calls must pass a zeroed stack slot, never a null va_list
 * pointing into page 0 (M3-10). Both direct and indirect variadic calls and
 * libc wrappers that read an optional argument (such as fcntl) are checked. */
#include <fcntl.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>

__attribute__((noinline)) static long read_extra(int x, ...)
{
	va_list ap;
	va_start(ap, x);
	uintptr_t addr = (uintptr_t)ap;
	long v = va_arg(ap, long);
	va_end(ap);
	if (addr < 65536)
		return -1;
	return v + x;
}

__attribute__((noinline)) static long read_two_extras(int x, ...)
{
	va_list ap;
	va_start(ap, x);
	uintptr_t addr = (uintptr_t)ap;
	long a = va_arg(ap, long);
	long b = va_arg(ap, long);
	va_end(ap);
	if (addr < 65536)
		return -1;
	(void)b;
	return a + x;
}

int main(void)
{
	long (*volatile fp)(int, ...) = read_extra;
	long direct = read_extra(42);
	long indirect = fp(100);
	long with_arg = read_extra(7, 35L);
	long two = read_two_extras(13);
	int fd_flags = fcntl(1, F_GETFD);
	printf("direct %ld\nindirect %ld\nwith_arg %ld\ntwo %ld\nfcntl %d\n",
		direct, indirect, with_arg, two, fd_flags);
	return 0;
}
