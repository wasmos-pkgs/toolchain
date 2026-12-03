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
__attribute__((__visibility__("hidden"))) long __wasm_cp_begin(long);
__attribute__((__visibility__("hidden"))) int __wasm_cp_again(long, long *);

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

/* Cancellation-point syscalls keep `n` a compile-time constant so __linux_dispatch emits the
 * typed linux.SYS_* import rather than linux.SYS__syscall. __wasm_cp_begin runs inside the
 * loop right before the host call (after the loop-header safepoint) so a SIGCANCEL handled at
 * a safepoint cannot mask signal 33 before entering a blocking syscall. __wasm_cp_again runs
 * deliverable signal handlers and cancels instead of restarting when an interrupted syscall
 * (-EINTR or __SUBMILLI_RESTART) observes an active cancellation request. */
static inline __attribute__((__always_inline__)) long __wasm_syscall_cp0(long n)
{
	long r;
	for (;;) {
		r = __wasm_cp_begin(n);
		if (__builtin_expect(r != 0, 0))
			return r;
		r = __linux_dispatch(n, 0, 0, 0, 0, 0, 0);
		if (__builtin_expect(!__wasm_cp_again(n, &r), 1))
			return r;
	}
}

static inline __attribute__((__always_inline__)) long __wasm_syscall_cp1(long n, long a)
{
	long r;
	for (;;) {
		r = __wasm_cp_begin(n);
		if (__builtin_expect(r != 0, 0))
			return r;
		r = __linux_dispatch(n, a, 0, 0, 0, 0, 0);
		if (__builtin_expect(!__wasm_cp_again(n, &r), 1))
			return r;
	}
}

static inline __attribute__((__always_inline__)) long __wasm_syscall_cp2(long n, long a, long b)
{
	long r;
	for (;;) {
		r = __wasm_cp_begin(n);
		if (__builtin_expect(r != 0, 0))
			return r;
		r = __linux_dispatch(n, a, b, 0, 0, 0, 0);
		if (__builtin_expect(!__wasm_cp_again(n, &r), 1))
			return r;
	}
}

static inline __attribute__((__always_inline__)) long __wasm_syscall_cp3(long n, long a, long b, long c)
{
	long r;
	for (;;) {
		r = __wasm_cp_begin(n);
		if (__builtin_expect(r != 0, 0))
			return r;
		r = __linux_dispatch(n, a, b, c, 0, 0, 0);
		if (__builtin_expect(!__wasm_cp_again(n, &r), 1))
			return r;
	}
}

static inline __attribute__((__always_inline__)) long __wasm_syscall_cp4(long n, long a, long b, long c, long d)
{
	long r;
	for (;;) {
		r = __wasm_cp_begin(n);
		if (__builtin_expect(r != 0, 0))
			return r;
		r = __linux_dispatch(n, a, b, c, d, 0, 0);
		if (__builtin_expect(!__wasm_cp_again(n, &r), 1))
			return r;
	}
}

static inline __attribute__((__always_inline__)) long __wasm_syscall_cp5(long n, long a, long b, long c, long d, long e)
{
	long r;
	for (;;) {
		r = __wasm_cp_begin(n);
		if (__builtin_expect(r != 0, 0))
			return r;
		r = __linux_dispatch(n, a, b, c, d, e, 0);
		if (__builtin_expect(!__wasm_cp_again(n, &r), 1))
			return r;
	}
}

static inline __attribute__((__always_inline__)) long __wasm_syscall_cp6(long n, long a, long b, long c, long d, long e, long f)
{
	long r;
	for (;;) {
		r = __wasm_cp_begin(n);
		if (__builtin_expect(r != 0, 0))
			return r;
		r = __linux_dispatch(n, a, b, c, d, e, f);
		if (__builtin_expect(!__wasm_cp_again(n, &r), 1))
			return r;
	}
}

#define IPC_64 0
