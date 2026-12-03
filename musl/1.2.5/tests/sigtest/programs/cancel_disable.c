/* With PTHREAD_CANCEL_DISABLE, a restartable syscall interrupted by an SA_RESTART signal
 * must still restart even if pthread_cancel was requested. Once PTHREAD_CANCEL_ENABLE is
 * restored, the next cancellation point cancels before issuing the syscall. */
#include <pthread.h>
#include "t.h"

static void handler(int sig)
{
	(void)sig;
	say("alarm\n");
	pthread_cancel(pthread_self());
}

static void cleanup(void *arg)
{
	(void)arg;
	say("cleanup\n");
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

	pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, 0);
	alarm(1);
	n = read(0, &c, 1);
	sayn("read", n);
	sayn("got x", c == 'x');

	pthread_setcancelstate(PTHREAD_CANCEL_ENABLE, 0);
	pthread_cleanup_push(cleanup, 0);
	(void)read(0, &c, 1);
	pthread_cleanup_pop(0);
	say("BUG: second read returned\n");
	return 1;
}
