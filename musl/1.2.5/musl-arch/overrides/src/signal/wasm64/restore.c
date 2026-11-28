#include <features.h>
#include <signal.h>
#include <stdint.h>
#include "syscall.h"
#include "kernel_block.h"

/* Signal delivery, libc's half (docs/abi.md section 10).
 *
 * The kernel never calls a handler. It sets `signal_pending` in the thread's kernel block, and
 * code that sees the flag calls __submilli_signal_poll, which asks the kernel for the next
 * signal and runs its handler as an ordinary call. */

/* sigaction() still passes a restorer; the kernel ignores it. */
hidden void __restore(void)
{
}

hidden void __restore_rt(void)
{
}

/* The frame the kernel builds for one delivery (docs/abi.md section 10.5). */
struct __submilli_sigframe {
	uint64_t handler;
	uint32_t flags;
	int32_t signo;
	uint64_t __reserved[2];
	siginfo_t info;
	ucontext_t uc;
};

_Static_assert(sizeof(siginfo_t) == 128, "siginfo_t must be 128 bytes");
_Static_assert(sizeof(ucontext_t) == 232, "ucontext_t must be 232 bytes");
_Static_assert(__builtin_offsetof(struct __submilli_sigframe, info) == 32, "sigframe.info");
_Static_assert(__builtin_offsetof(struct __submilli_sigframe, uc) == 160, "sigframe.uc");
_Static_assert(__builtin_offsetof(ucontext_t, uc_sigmask) == 40, "ucontext.uc_sigmask");
_Static_assert(__builtin_offsetof(ucontext_t, uc_mcontext) == 168, "ucontext.uc_mcontext");

__asm__(".globaltype __stack_pointer, i64\n");

static inline __attribute__((__always_inline__)) uintptr_t get_sp(void)
{
	uintptr_t sp;
	__asm__("global.get __stack_pointer\n\t"
	        "local.set %0"
	        : "=r"(sp));
	return sp;
}

static inline __attribute__((__always_inline__)) void set_sp(uintptr_t sp)
{
	__asm__("local.get %0\n\t"
	        "global.set __stack_pointer"
	        : : "r"(sp));
}

/* Runs every deliverable handler, then returns. A handler may leave through siglongjmp or
 * longjmp, in which case this function does not return; the jump restores `sig_depth`.
 *
 * Exported: postlink's loop polls call it, and the kernel calls it on behalf of RV64 code.
 *
 * Never inlined. The calls to handlers must stay inside this function, which postlink knows
 * by its export name and leaves out of fork analysis (docs/abi.md section 8.2). A copy of the
 * body inlined into __submilli_syscall_again would put those calls into a function that every
 * syscall wrapper calls, and then one handler-shaped function that forks makes every caller
 * of every syscall fork-instrumented: 1392 of busybox's 1867 functions, against 335. */
__attribute__((__visibility__("default"), __export_name__("__submilli_signal_poll"),
               __noinline__))
void __submilli_signal_poll(void)
{
	for (;;) {
		/* The kernel writes the frame below this stack pointer, or on the alternate
		 * stack when the handler asks for it. Nothing of ours is live below it. */
		uintptr_t sp = get_sp();
		struct __submilli_sigframe *frame =
			(struct __submilli_sigframe *)__linux_sys_sigdeliver((long)sp);
		if (!frame)
			return;

		volatile uint32_t *depth = __submilli_kb_u32(__SUBMILLI_KB_SIG_DEPTH);
		set_sp((uintptr_t)frame);
		*depth = *depth + 1;
		if (frame->flags & SA_SIGINFO)
			((void (*)(int, siginfo_t *, void *))(uintptr_t)frame->handler)(
				frame->signo, &frame->info, &frame->uc);
		else
			((void (*)(int))(uintptr_t)frame->handler)(frame->signo);
		*depth = *depth - 1;
		set_sp(sp);

		/* Restores the signal mask from frame->uc.uc_sigmask. */
		__linux_sys_rt_sigreturn((long)frame);
	}
}

/* The end of every syscall wrapper (docs/abi.md section 5.5): run the handlers that became
 * deliverable, then say whether the syscall has to be issued again. */
hidden int __submilli_syscall_again(long r)
{
	if (*__submilli_kb_u32(__SUBMILLI_KB_SIGNAL_PENDING))
		__submilli_signal_poll();
	return r == __SUBMILLI_RESTART;
}
