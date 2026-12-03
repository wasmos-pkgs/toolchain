#include "pthread_impl.h"
#include "syscall.h"

static long dummy_cancel(void)
{
	return 0;
}
weak_alias(dummy_cancel, __cancel);

hidden const char __cp_begin[1] = { 0 };
hidden const char __cp_end[1] = { 0 };
hidden const char __cp_cancel[1] = { 0 };

/* Pre-syscall cancellation check matching upstream __syscall_cp_c:
 * - PTHREAD_CANCEL_DISABLE suppresses cancellation completely (even if cancelasync).
 * - PTHREAD_CANCEL_MASKED cancels (returning -ECANCELED without issuing the syscall),
 *   except for SYS_close.
 * - PTHREAD_CANCEL_ENABLE cancels (terminating the thread via pthread_exit). */
hidden long __wasm_cp_begin(long nr)
{
	pthread_t self = __pthread_self();
	if (!self || !self->cancel)
		return 0;
	int st = self->canceldisable;
	if (st == PTHREAD_CANCEL_DISABLE)
		return 0;
	if (st != PTHREAD_CANCEL_ENABLE && nr == SYS_close)
		return 0;
	return __cancel();
}

/* Post-syscall epilogue for cancellation-point syscalls:
 * Drain deliverable signals before deciding whether to restart. If the syscall was
 * interrupted (-EINTR or __SUBMILLI_RESTART from an SA_RESTART signal such as SIGCANCEL)
 * and cancellation is active and not disabled, act on cancellation instead of restarting.
 * Never cancel after SYS_close has run, matching upstream musl. */
hidden int __wasm_cp_again(long nr, long *rp)
{
	int again = __submilli_syscall_again(*rp);
	if ((again || *rp == -EINTR) && nr != SYS_close) {
		pthread_t self = __pthread_self();
		if (self && self->cancel && self->canceldisable != PTHREAD_CANCEL_DISABLE) {
			*rp = __cancel();
			return 0;
		}
	}
	return again;
}

hidden long __syscall_cp_asm(volatile void *cancel_ptr, syscall_arg_t nr,
                             syscall_arg_t u, syscall_arg_t v, syscall_arg_t w,
                             syscall_arg_t x, syscall_arg_t y, syscall_arg_t z)
{
	long r;
	for (;;) {
		if (*(volatile int *)cancel_ptr)
			return __cancel();
		r = __linux_sys_fallback(nr, u, v, w, x, y, z);
		if (!__wasm_cp_again(nr, &r))
			return r;
	}
}
