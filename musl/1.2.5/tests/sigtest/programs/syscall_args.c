/* syscall() reads every argument as a long. Since ABI 2.2 every variadic argument takes an
 * 8-byte slot and an int is sign-extended in it, so calls that pass ints, several of them in a
 * row, reach the kernel unchanged; with 4-byte slots they arrived shifted. The syscall numbers
 * come from <asm/unistd.h>, which needs <asm/unistd_64.h> in the sysroot. */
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
