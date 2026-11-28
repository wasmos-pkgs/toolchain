/* An interrupted read is reissued when the handler has SA_RESTART, and fails with EINTR when
 * it does not. The restart code itself never reaches the program. */
#include "t.h"

static void handler(int sig)
{
	(void)sig;
	say("alarm\n");
}

int main(void)
{
	struct sigaction sa;
	char c = '?';
	long n;

	memset(&sa, 0, sizeof sa);
	sa.sa_handler = handler;
	sa.sa_flags = SA_RESTART;
	sigaction(SIGALRM, &sa, 0);
	alarm(1);
	n = read(0, &c, 1);
	sayn("read", n);
	sayn("got x", c == 'x');

	sa.sa_flags = 0;
	sigaction(SIGALRM, &sa, 0);
	alarm(1);
	errno = 0;
	n = read(0, &c, 1);
	sayn("read", n);
	sayn("errno is EINTR", errno == EINTR);
	return 0;
}
