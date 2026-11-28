#include <setjmp.h>
#include <stdint.h>
#include "kernel_block.h"

/* jmp_buf (docs/abi.md section 11): word 0 is the invocation that called setjmp, word 1 the
 * label to resume at, word 2 the signal-handler depth at the time of the call. */
struct __wasm_jmp_slot {
	void *func_invocation_id;
	int label;
	uint64_t sig_depth;
};

_Static_assert(__builtin_offsetof(struct __wasm_jmp_slot, sig_depth) == 16, "jmp_buf word 2");
_Static_assert(sizeof(struct __wasm_jmp_slot) <= sizeof(jmp_buf), "jmp_buf too small");

void __wasm_setjmp(void *env, int label, void *func_invocation_id)
{
	struct __wasm_jmp_slot *slot = (struct __wasm_jmp_slot *)env;
	slot->func_invocation_id = func_invocation_id;
	slot->label = label;
	slot->sig_depth = *__submilli_kb_u32(__SUBMILLI_KB_SIG_DEPTH);
}

int __wasm_setjmp_test(void *env, void *func_invocation_id)
{
	struct __wasm_jmp_slot *slot = (struct __wasm_jmp_slot *)env;
	if (slot->func_invocation_id == func_invocation_id)
		return slot->label;
	return 0;
}

#undef setjmp
#undef _setjmp

int setjmp(jmp_buf env)
{
	(void)env;
	return 0;
}

int _setjmp(jmp_buf env)
{
	(void)env;
	return 0;
}
