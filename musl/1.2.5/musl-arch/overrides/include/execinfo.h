#ifndef _EXECINFO_H
#define _EXECINFO_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

int backtrace(void **buffer, int size);
char **backtrace_symbols(void *const *buffer, int size);
void backtrace_symbols_fd(void *const *buffer, int size, int fd);

/* WasmOS-native structured DWARF symbolication (docs/abi.md §15). */
#define SUBMILLI_BACKTRACE_FLAG_HAS_DWARF (1u << 0)
#define SUBMILLI_BACKTRACE_FLAG_INLINED   (1u << 1)
#define SUBMILLI_BACKTRACE_FLAG_TRUNCATED (1u << 2)

struct submilli_backtrace_sym {
	uint32_t size;
	uint32_t flags;
	uint64_t module_offset;
	uint64_t func_offset;
	uint32_t func_index;
	uint32_t line;
	uint32_t column;
	uint32_t module_off;
	uint32_t symbol_off;
	uint32_t file_off;
};

long __submilli_backtrace_symbolize(const void *pc, void *buf, size_t cap);

#ifdef __cplusplus
}
#endif

#endif
