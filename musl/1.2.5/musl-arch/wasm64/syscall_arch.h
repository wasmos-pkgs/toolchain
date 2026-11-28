#define __SYSCALL_LL_E(x) (x)
#define __SYSCALL_LL_O(x) (x)

#include <bits/linux_syscalls.h>

/* Every syscall ends the same way (docs/abi.md section 5.5): if a signal became deliverable,
 * its handler runs before the wrapper returns, and if the kernel returned the restart code the
 * syscall is issued again. The restart code never reaches the caller.
 *
 * __submilli_syscall_again is in src/signal/wasm64/restore.c. Calls made directly through
 * __linux_sys_* (fork, sigdeliver, rt_sigreturn, dlopen) skip this on purpose. */
__attribute__((__visibility__("hidden"))) int __submilli_syscall_again(long);

static inline __attribute__((__always_inline__)) long __syscall0(long n)
{
	long r;
	do r = __linux_dispatch(n, 0, 0, 0, 0, 0, 0);
	while (__builtin_expect(__submilli_syscall_again(r), 0));
	return r;
}

static inline __attribute__((__always_inline__)) long __syscall1(long n, long a)
{
	long r;
	do r = __linux_dispatch(n, a, 0, 0, 0, 0, 0);
	while (__builtin_expect(__submilli_syscall_again(r), 0));
	return r;
}

static inline __attribute__((__always_inline__)) long __syscall2(long n, long a, long b)
{
	long r;
	do r = __linux_dispatch(n, a, b, 0, 0, 0, 0);
	while (__builtin_expect(__submilli_syscall_again(r), 0));
	return r;
}

static inline __attribute__((__always_inline__)) long __syscall3(long n, long a, long b, long c)
{
	long r;
	do r = __linux_dispatch(n, a, b, c, 0, 0, 0);
	while (__builtin_expect(__submilli_syscall_again(r), 0));
	return r;
}

static inline __attribute__((__always_inline__)) long __syscall4(long n, long a, long b, long c, long d)
{
	long r;
	do r = __linux_dispatch(n, a, b, c, d, 0, 0);
	while (__builtin_expect(__submilli_syscall_again(r), 0));
	return r;
}

static inline __attribute__((__always_inline__)) long __syscall5(long n, long a, long b, long c, long d, long e)
{
	long r;
	do r = __linux_dispatch(n, a, b, c, d, e, 0);
	while (__builtin_expect(__submilli_syscall_again(r), 0));
	return r;
}

static inline __attribute__((__always_inline__)) long __syscall6(long n, long a, long b, long c, long d, long e, long f)
{
	long r;
	do r = __linux_dispatch(n, a, b, c, d, e, f);
	while (__builtin_expect(__submilli_syscall_again(r), 0));
	return r;
}

#define IPC_64 0
