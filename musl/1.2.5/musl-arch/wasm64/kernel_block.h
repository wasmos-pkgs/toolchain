#ifndef _WASM64_KERNEL_BLOCK_H
#define _WASM64_KERNEL_BLOCK_H

/* The per-thread kernel block (docs/abi.md section 6).
 *
 * The kernel allocates it and publishes its address in the imported global
 * submilli.__kernel_block, which always holds the block of the thread that is running. These
 * offsets mirror the `kernel_block` module of the wasmos-abi crate. */

#include <stdint.h>

#define __SUBMILLI_KB_STATE          0   /* u32: 0 running, 1 unwinding, 2 rewinding */
#define __SUBMILLI_KB_SIGNAL_PENDING 4   /* u32: written by the kernel only */
#define __SUBMILLI_KB_SIG_DEPTH      40  /* u32: handlers running on this thread; libc's */

/* The restart code (docs/abi.md section 5.5). It never reaches the application. */
#define __SUBMILLI_RESTART (-512L)

__asm__(".globaltype __kernel_block, i64\n"
        ".import_module __kernel_block, submilli\n"
        ".import_name __kernel_block, __kernel_block\n");

static inline __attribute__((__always_inline__)) unsigned char *__submilli_kernel_block(void)
{
	unsigned char *kb;
	__asm__("global.get __kernel_block\n\t"
	        "local.set %0"
	        : "=r"(kb));
	return kb;
}

static inline __attribute__((__always_inline__)) volatile uint32_t *__submilli_kb_u32(int off)
{
	return (volatile uint32_t *)(__submilli_kernel_block() + off);
}

#endif
