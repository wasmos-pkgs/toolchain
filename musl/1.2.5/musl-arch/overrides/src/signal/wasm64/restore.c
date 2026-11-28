#include <features.h>
#include <signal.h>
#include "syscall.h"

hidden void __restore(void)
{
	__linux_sys_rt_sigreturn(0);
}

hidden void __restore_rt(void)
{
	__linux_sys_rt_sigreturn(0);
}

/* Host signal delivery entry point exported to the OS kernel. */
__attribute__((__visibility__("default")))
void __submilli_signal_deliver(void (*handler)(int, siginfo_t *, void *),
                               int sig, siginfo_t *info, void *ucontext)
{
	handler(sig, info, ucontext);
	__linux_sys_rt_sigreturn(0);
}
