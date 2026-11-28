/* libc's lock primitives, and the compiler runtime's 16-byte and generic-size atomics, give
 * the right results. The test host runs one thread, so this checks what each operation
 * returns, not that it is atomic; `lock_primitives_are_atomic` in tests/programs.rs looks at
 * the instructions. */
#include "t.h"
#include <pthread.h>

/* The point is to call the runtime's locked routines. */
#pragma clang diagnostic ignored "-Watomic-alignment"
#include <semaphore.h>
#include <stdatomic.h>
#include <stdlib.h>

static int once_runs;

static void once_fn(void)
{
	once_runs++;
}

struct triple {
	long a, b, c;
};

static _Atomic __int128 big;
static _Atomic long double ld;
static _Atomic struct triple tri;
static _Atomic long small;

int main(void)
{
	pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
	sayn("mutex trylock", pthread_mutex_trylock(&m));
	sayn("mutex trylock busy", pthread_mutex_trylock(&m) == EBUSY);
	sayn("mutex unlock", pthread_mutex_unlock(&m));
	sayn("mutex lock", pthread_mutex_lock(&m));
	sayn("mutex unlock", pthread_mutex_unlock(&m));

	pthread_spinlock_t s;
	pthread_spin_init(&s, PTHREAD_PROCESS_PRIVATE);
	sayn("spin trylock", pthread_spin_trylock(&s));
	sayn("spin trylock busy", pthread_spin_trylock(&s) == EBUSY);
	sayn("spin unlock", pthread_spin_unlock(&s));

	sem_t sem;
	int v;
	sem_init(&sem, 0, 1);
	sayn("sem trywait", sem_trywait(&sem));
	sayn("sem trywait empty", sem_trywait(&sem) == -1 && errno == EAGAIN);
	sem_post(&sem);
	sem_getvalue(&sem, &v);
	sayn("sem value", v);

	pthread_once_t o = PTHREAD_ONCE_INIT;
	pthread_once(&o, once_fn);
	pthread_once(&o, once_fn);
	sayn("once runs", once_runs);

	/* malloc takes libc's internal lock (__lock) once a thread has been created. */
	void *volatile p = malloc(100);
	free(p);

	/* 16 bytes: __atomic_*_16 in the compiler runtime. */
	__int128 hi = (__int128)1 << 100;
	atomic_store(&big, hi + 5);
	__int128 exp = hi + 5;
	sayn("cas128", atomic_compare_exchange_strong(&big, &exp, hi + 7));
	exp = 0;
	sayn("cas128 mismatch", atomic_compare_exchange_strong(&big, &exp, 1));
	sayn("cas128 saw high", (long)(exp >> 100));
	sayn("cas128 saw low", (long)(exp & 0xff));
	atomic_fetch_add(&big, (__int128)1 << 64);
	__int128 now = atomic_load(&big);
	sayn("add128 bits 64-127", (long)(now >> 64));
	sayn("add128 bits 0-63", (long)(now & 0xffffffffffffffff));
	sayn("xchg128 old low", (long)(atomic_exchange(&big, 3) & 0xff));
	sayn("xchg128 new", (long)atomic_load(&big));

	atomic_store(&ld, 1.5L);
	ld += 2.25L;
	sayn("long double x100", (long)(atomic_load(&ld) * 100));

	/* 24 bytes: the generic __atomic_load, __atomic_store and __atomic_compare_exchange. */
	struct triple t1 = { 1, 2, 3 }, t2 = { 4, 5, 6 }, seen;
	atomic_store(&tri, t1);
	seen = t1;
	sayn("cas24", atomic_compare_exchange_strong(&tri, &seen, t2));
	seen = atomic_load(&tri);
	sayn("load24", seen.a * 100 + seen.b * 10 + seen.c);

	sayn("lock free 16", atomic_is_lock_free(&big));
	sayn("lock free 8", atomic_is_lock_free(&small));
	return 0;
}
