#define _GNU_SOURCE
#include <dlfcn.h>
#include <execinfo.h>
#include <stdint.h>
#include <string.h>
#include "syscall.h"

#define WASM_PC_TAG_BIT (1ULL << 63)

static _Thread_local char dladdr_bt_buf[512];

static int wasm_dladdr(const void *addr, Dl_info *info)
{
	if (!info)
		return 0;

	uintptr_t raw = (uintptr_t)addr;
	if ((raw & WASM_PC_TAG_BIT) != 0) {
		long r = __linux_sys_backtrace_symbolize(
			(long)raw, (long)(uintptr_t)dladdr_bt_buf, (long)sizeof dladdr_bt_buf);
		if (r < (long)sizeof(struct submilli_backtrace_sym))
			return 0;
		struct submilli_backtrace_sym s;
		memcpy(&s, dladdr_bt_buf, sizeof s);
		info->dli_fname = (s.module_off >= sizeof s && s.module_off < (uint32_t)r)
			? (dladdr_bt_buf + s.module_off) : 0;
		info->dli_fbase = 0;
		info->dli_sname = (s.symbol_off >= sizeof s && s.symbol_off < (uint32_t)r)
			? (dladdr_bt_buf + s.symbol_off) : 0;
		info->dli_saddr = (void *)(raw - (uintptr_t)s.func_offset);
		return 1;
	}

	long r = __linux_sys_dladdr((long)addr, (long)info);
	return r > 0 ? 1 : 0;
}

weak_alias(wasm_dladdr, dladdr);
