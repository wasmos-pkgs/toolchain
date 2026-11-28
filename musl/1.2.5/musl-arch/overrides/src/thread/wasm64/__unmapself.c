#include "pthread_impl.h"
#include "syscall.h"

void __unmapself(void *base, size_t size)
{
	__linux_sys_munmap((long)base, (long)size);
	for (;;)
		__linux_sys_exit(0);
}
