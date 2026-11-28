#include <errno.h>
#include "syscall.h"

/* ABI v2 defines SYS_riscv_flush_icache (259): memory mapped PROT_EXEC holds RV64 code, and a
 * program must flush after writing it. musl's generic src/linux/cache.c first looks the call up
 * in a vDSO through __vdsosym, which this target does not have, so libc.so failed to link once
 * the number appeared in the syscall header. Call the kernel directly. */
int __riscv_flush_icache(void *start, void *end, unsigned long int flags)
{
	return syscall(SYS_riscv_flush_icache, start, end, flags);
}
weak_alias(__riscv_flush_icache, riscv_flush_icache);
