/* syscall() reads every argument as a long, but a variadic int takes 4 bytes in the Wasm C
 * ABI's argument buffer. <unistd.h> converts each argument to long first, so calls that pass
 * ints, several of them in a row, reach the kernel unchanged. The syscall numbers come from
 * <asm/unistd.h>, which needs <asm/unistd_64.h> in the sysroot. */
#include "t.h"
#include <asm/unistd.h>
#include <fcntl.h>
#include <sys/syscall.h>

static volatile int got;

static void handler(int sig)
{
	got = sig;
}

int main(void)
{
	int fd = 1;
	int cmd = F_GETFD;
	int pid = (int)syscall(__NR_getpid);
	int tid = (int)syscall(__NR_gettid);
	int sig = SIGUSR1;
	char msg[] = "write\n";
	int len = 6;

	signal(SIGUSR1, handler);
	/* Two ints, then a third: the third would be read from the wrong place. */
	sayn("fcntl", syscall(__NR_fcntl, fd, cmd, 0));
	/* An int, a pointer and an int. */
	sayn("written", syscall(__NR_write, fd, msg, len));
	/* Three ints in a row. */
	sayn("tgkill", syscall(__NR_tgkill, pid, tid, sig));
	sayn("got", got);
	sayn("same number", __NR_getpid == SYS_getpid);
	return 0;
}
