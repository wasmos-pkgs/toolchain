/* pthread_cond_wait sets PTHREAD_CANCEL_MASKED around its futex wait. When cancellation
 * arrives while waiting (simulated by a SIGALRM handler interrupting FUTEX_WAIT with -EINTR),
 * __wasm_cp_again must act on PTHREAD_CANCEL_MASKED, return -ECANCELED, and let
 * pthread_cond_wait relock the mutex, restore cancelstate, run cleanup handlers, and exit. */
#include <pthread.h>
#include "t.h"

static pthread_mutex_t mx = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;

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
	pthread_mutex_unlock(&mx);
}

int main(void)
{
	struct sigaction sa;
	memset(&sa, 0, sizeof sa);
	sa.sa_handler = handler;
	sa.sa_flags = 0;
	sigaction(SIGALRM, &sa, 0);

	pthread_mutex_lock(&mx);
	pthread_cleanup_push(cleanup, 0);
	alarm(1);
	pthread_cond_wait(&cv, &mx);
	pthread_cleanup_pop(0);
	say("BUG: returned\n");
	return 1;
}
