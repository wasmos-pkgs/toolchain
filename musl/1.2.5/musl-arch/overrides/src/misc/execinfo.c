#define _GNU_SOURCE
#include <execinfo.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include "syscall.h"

_Static_assert(sizeof(struct submilli_backtrace_sym) == 48,
	"submilli_backtrace_sym ABI v2 layout mismatch");

#define BT_MAX_FRAMES 256
#define BT_SYM_BUF_LEN 512
#define BT_LINE_BUF_LEN 768

long __submilli_backtrace_symbolize(const void *pc, void *buf, size_t cap)
{
	return __linux_sys_backtrace_symbolize((long)(uintptr_t)pc, (long)(uintptr_t)buf, (long)cap);
}

__attribute__((__noinline__))
int backtrace(void **buffer, int size)
{
	if (!buffer || size <= 0)
		return 0;
	/* Skip frame 0 (this `backtrace` wrapper itself). */
	long n = __linux_sys_backtrace((long)(uintptr_t)buffer, size, 1);
	return n > 0 ? (int)n : 0;
}

static size_t append_bytes(char *dst, size_t cap, size_t pos, const char *src, size_t len)
{
	if (pos >= cap)
		return pos;
	size_t avail = cap - pos - 1;
	size_t n = len < avail ? len : avail;
	if (n > 0)
		memcpy(dst + pos, src, n);
	pos += n;
	dst[pos] = '\0';
	return pos;
}

static size_t append_cstr(char *dst, size_t cap, size_t pos, const char *s)
{
	return s ? append_bytes(dst, cap, pos, s, strlen(s)) : pos;
}

static size_t append_u64_hex(char *dst, size_t cap, size_t pos, uint64_t v)
{
	static const char hex[] = "0123456789abcdef";
	char tmp[20];
	size_t n = 0;
	if (v == 0) {
		tmp[n++] = '0';
	} else {
		while (v != 0 && n < sizeof tmp) {
			tmp[n++] = hex[v & 0xf];
			v >>= 4;
		}
	}
	for (size_t i = 0; i < n / 2; i++) {
		char c = tmp[i];
		tmp[i] = tmp[n - 1 - i];
		tmp[n - 1 - i] = c;
	}
	return append_bytes(dst, cap, pos, tmp, n);
}

static size_t append_u64_dec(char *dst, size_t cap, size_t pos, uint64_t v)
{
	char tmp[24];
	size_t n = 0;
	if (v == 0) {
		tmp[n++] = '0';
	} else {
		while (v != 0 && n < sizeof tmp) {
			tmp[n++] = (char)('0' + (v % 10));
			v /= 10;
		}
	}
	for (size_t i = 0; i < n / 2; i++) {
		char c = tmp[i];
		tmp[i] = tmp[n - 1 - i];
		tmp[n - 1 - i] = c;
	}
	return append_bytes(dst, cap, pos, tmp, n);
}

static size_t format_frame(const void *pc, char *out, size_t cap)
{
	char symbuf[BT_SYM_BUF_LEN];
	size_t pos = 0;
	if (cap == 0)
		return 0;
	out[0] = '\0';

	long r = __submilli_backtrace_symbolize(pc, symbuf, sizeof symbuf);
	if (r >= (long)sizeof(struct submilli_backtrace_sym)) {
		struct submilli_backtrace_sym s;
		memcpy(&s, symbuf, sizeof s);
		const char *mod = (s.module_off >= sizeof s && s.module_off < (uint32_t)r)
			? (symbuf + s.module_off) : "";
		const char *sym = (s.symbol_off >= sizeof s && s.symbol_off < (uint32_t)r)
			? (symbuf + s.symbol_off) : "";
		const char *file = (s.file_off >= sizeof s && s.file_off < (uint32_t)r)
			? (symbuf + s.file_off) : "";

		if (mod[0])
			pos = append_cstr(out, cap, pos, mod);
		if (sym[0]) {
			pos = append_cstr(out, cap, pos, "(");
			pos = append_cstr(out, cap, pos, sym);
			if (s.flags & SUBMILLI_BACKTRACE_FLAG_INLINED)
				pos = append_cstr(out, cap, pos, " [inlined]");
			pos = append_cstr(out, cap, pos, "+0x");
			pos = append_u64_hex(out, cap, pos, s.func_offset);
			pos = append_cstr(out, cap, pos, ")");
		}
		if (file[0] && s.line > 0) {
			pos = append_cstr(out, cap, pos, " [");
			pos = append_cstr(out, cap, pos, file);
			pos = append_cstr(out, cap, pos, ":");
			pos = append_u64_dec(out, cap, pos, s.line);
			if (s.column > 0) {
				pos = append_cstr(out, cap, pos, ":");
				pos = append_u64_dec(out, cap, pos, s.column);
			}
			pos = append_cstr(out, cap, pos, "]");
		}
		if (pos > 0)
			pos = append_cstr(out, cap, pos, " ");
	}
	pos = append_cstr(out, cap, pos, "[0x");
	pos = append_u64_hex(out, cap, pos, (uint64_t)(uintptr_t)pc);
	pos = append_cstr(out, cap, pos, "]");
	return pos;
}

/* Async-signal-safe: uses only stack buffers and direct SYS_write. */
void backtrace_symbols_fd(void *const *buffer, int size, int fd)
{
	char line[BT_LINE_BUF_LEN];
	if (!buffer || size <= 0 || fd < 0)
		return;
	for (int i = 0; i < size; i++) {
		size_t len = format_frame(buffer[i], line, sizeof line - 1);
		line[len++] = '\n';
		size_t written = 0;
		while (written < len) {
			long w = __syscall3(SYS_write, fd, (long)(uintptr_t)(line + written),
				(long)(len - written));
			if (w <= 0)
				break;
			written += (size_t)w;
		}
	}
}

char **backtrace_symbols(void *const *buffer, int size)
{
	if (!buffer || size < 0)
		return 0;
	if (size == 0)
		return malloc(1);

	char line[BT_LINE_BUF_LEN];
	size_t count = (size_t)size;
	size_t ptr_bytes = count * sizeof(char *);
	size_t str_bytes = 0;

	for (size_t i = 0; i < count; i++)
		str_bytes += format_frame(buffer[i], line, sizeof line) + 1;

	char *block = malloc(ptr_bytes + str_bytes);
	if (!block)
		return 0;

	char **ptrs = (char **)block;
	char *cursor = block + ptr_bytes;
	char *end = block + ptr_bytes + str_bytes;

	for (size_t i = 0; i < count; i++) {
		size_t avail = (size_t)(end - cursor);
		size_t len = format_frame(buffer[i], cursor, avail);
		ptrs[i] = cursor;
		cursor += len + 1;
	}
	return ptrs;
}

/*
 * Itanium / libunwind `_Unwind_Backtrace`, `_Unwind_GetIP`, and `_Unwind_GetIPInfo`.
 *
 * `struct _Unwind_Context` matches LLVM's `libunwind/src/Unwind-wasm.c` layout
 * (`{ uintptr_t ip; uintptr_t lsda; }`) where `_Unwind_GetIP` returns `ctx->ip + 2`.
 * Defining `_Unwind_GetIP` weakly here ensures C and Rust programs that do not link
 * `libc++abi.a` get a working unwinder, while C++ programs linking `libc++abi.a` use
 * the strong definition in `Unwind-wasm.o` with identical semantics.
 */
struct _Unwind_Context {
	uintptr_t ip;
	uintptr_t lsda;
};

typedef int _Unwind_Reason_Code;
typedef _Unwind_Reason_Code (*_Unwind_Trace_Fn)(struct _Unwind_Context *, void *);

__attribute__((__weak__))
uintptr_t _Unwind_GetIP(struct _Unwind_Context *ctx)
{
	return ctx ? ctx->ip + 2 : 0;
}

__attribute__((__weak__))
uintptr_t _Unwind_GetIPInfo(struct _Unwind_Context *ctx, int *ip_before_insn)
{
	if (ip_before_insn)
		*ip_before_insn = 1;
	return _Unwind_GetIP(ctx);
}

__attribute__((__weak__, __noinline__))
_Unwind_Reason_Code _Unwind_Backtrace(_Unwind_Trace_Fn trace, void *arg)
{
	if (!trace)
		return 5; /* _URC_END_OF_STACK */

	void *pcs[BT_MAX_FRAMES];
	/* Skip frame 0 (this `_Unwind_Backtrace` wrapper itself). */
	long n = __linux_sys_backtrace((long)(uintptr_t)pcs, BT_MAX_FRAMES, 1);
	if (n <= 0)
		return 5; /* _URC_END_OF_STACK */

	for (long i = 0; i < n; i++) {
		struct _Unwind_Context ctx;
		ctx.ip = (uintptr_t)pcs[i] - 2;
		ctx.lsda = 0;
		_Unwind_Reason_Code rc = trace(&ctx, arg);
		if (rc != 0) /* != _URC_NO_REASON */
			return rc;
	}
	return 5; /* _URC_END_OF_STACK */
}
