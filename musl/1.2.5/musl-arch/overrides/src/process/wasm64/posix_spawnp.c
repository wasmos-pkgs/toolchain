#define _GNU_SOURCE
#include <spawn.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <limits.h>

/* The PATH search is libc's (docs/abi.md section 9): one SYS_spawn per candidate, going on to
 * the next one on ENOENT, ENOTDIR and EACCES, as __execvpe does. Upstream musl ran __execvpe in
 * the vfork child instead. */

int posix_spawnp(pid_t *restrict res, const char *restrict file,
	const posix_spawn_file_actions_t *fa,
	const posix_spawnattr_t *restrict attr,
	char *const argv[restrict], char *const envp[restrict])
{
	const char *p, *z, *path;
	size_t l, k;
	int seen_eacces = 0, ec;

	if (!*file) return ENOENT;
	if (strchr(file, '/'))
		return posix_spawn(res, file, fa, attr, argv, envp);

	path = getenv("PATH");
	if (!path) path = "/usr/local/bin:/bin:/usr/bin";
	k = strnlen(file, NAME_MAX+1);
	if (k > NAME_MAX) return ENAMETOOLONG;
	l = strnlen(path, PATH_MAX-1)+1;

	for (p=path; ; p=z) {
		char b[l+k+1];
		z = __strchrnul(p, ':');
		if (z-p >= l) {
			if (!*z++) break;
			continue;
		}
		memcpy(b, p, z-p);
		b[z-p] = '/';
		memcpy(b+(z-p)+(z>p), file, k+1);
		ec = posix_spawn(res, b, fa, attr, argv, envp);
		switch (ec) {
		case 0:
			return 0;
		case EACCES:
			seen_eacces = 1;
		case ENOENT:
		case ENOTDIR:
			break;
		default:
			return ec;
		}
		if (!*z++) break;
	}
	return seen_eacces ? EACCES : ENOENT;
}
