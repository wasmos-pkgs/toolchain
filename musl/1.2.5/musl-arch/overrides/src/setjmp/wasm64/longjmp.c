#include <setjmp.h>
#include <stdint.h>
#include "kernel_block.h"

struct __wasm_longjmp_args {
	void *env;
	int val;
};

static _Thread_local struct __wasm_longjmp_args __longjmp_payload;

_Noreturn void __wasm_longjmp(void *env, int val)
{
	if (val == 0)
		val = 1;
	/* A jump out of a signal handler skips the code that counts the handler as finished.
	 * Put the depth back to what it was at setjmp (word 2 of the jmp_buf), so the kernel
	 * does not keep refusing fork as "inside a handler". */
	*__submilli_kb_u32(__SUBMILLI_KB_SIG_DEPTH) = (uint32_t)((uint64_t *)env)[2];
	__longjmp_payload.env = env;
	__longjmp_payload.val = val;
	__builtin_wasm_throw(1, &__longjmp_payload);
}

#undef longjmp
#undef _longjmp

_Noreturn void longjmp(jmp_buf env, int val)
{
	__wasm_longjmp(env, val);
}

_Noreturn void _longjmp(jmp_buf env, int val)
{
	__wasm_longjmp(env, val);
}
