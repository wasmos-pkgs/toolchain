/* A restartable cancellation-point syscall (read) interrupted by an SA_RESTART signal when
 * cancellation becomes pending must cancel instead of restarting the syscall. */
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

	memset(&sa, 0, sizeof sa);
	sa.sa_handler = handler;
	sa.sa_flags = SA_RESTART;
	sigaction(SIGALRM, &sa, 0);

	pthread_cleanup_push(cleanup, 0);
	alarm(1);
	(void)read(0, &c, 1);
	pthread_cleanup_pop(0);
	say("BUG: read returned\n");
	return 1;
}
