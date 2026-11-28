#define _GNU_SOURCE
#include <spawn.h>
#include <signal.h>
#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
#include <pthread.h>
#include "syscall.h"
#include "../fdop.h"

/* posix_spawn is one system call on Wasm (docs/abi.md section 9).
 *
 * Upstream musl starts the child with clone(CLONE_VM|CLONE_VFORK) and runs the file actions
 * and execve in it. A Wasm stack cannot be shared or copied, so here the kernel does all of
 * that itself: SYS_spawn takes the path, argv, envp, the attributes and the file actions, and
 * either returns the child's pid or fails with the errno that execve or an action would have
 * produced. Nothing in this file can reach fork, so a program that only spawns, system() and
 * popen() included, needs no fork instrumentation. */

struct submilli_spawn_args {        /* 56 bytes */
	uint64_t size;
	uint64_t flags;
	uint64_t actions;
	uint64_t actions_len;
	uint64_t sigmask;
	uint64_t sigdefault;
	int32_t  pgroup;
	uint32_t reserved;
};

struct submilli_spawn_action {      /* 32 bytes */
	uint32_t op;
	int32_t  fd;
	int32_t  newfd;
	int32_t  oflag;
	uint32_t mode;
	uint32_t reserved;
	uint64_t path;
};

_Static_assert(sizeof(struct submilli_spawn_args) == 56, "submilli_spawn_args layout");
_Static_assert(sizeof(struct submilli_spawn_action) == 32, "submilli_spawn_action layout");

/* The kernel takes signal sets of 64 bits, bit n-1 for signal n: the first word of sigset_t. */
static uint64_t first_word(const sigset_t *set)
{
	return (uint64_t)((const unsigned long *)set)[0];
}

#define STACK_ACTIONS 16

int posix_spawn(pid_t *restrict res, const char *restrict path,
	const posix_spawn_file_actions_t *fa,
	const posix_spawnattr_t *restrict attr,
	char *const argv[restrict], char *const envp[restrict])
{
	struct submilli_spawn_action stack_acts[STACK_ACTIONS];
	struct submilli_spawn_action *acts = stack_acts;
	struct submilli_spawn_args args = { .size = sizeof args };
	size_t n = 0, i;
	struct fdop *op, *tail = 0;
	long r;
	int cs;

	if (attr) {
		args.flags = (unsigned short)attr->__flags;
		args.pgroup = attr->__pgrp;
		args.sigmask = first_word(&attr->__mask);
		args.sigdefault = first_word(&attr->__def);
	}

	/* The newest action is at the head of musl's list; the kernel takes them oldest first. */
	if (fa && fa->__actions) {
		for (op = fa->__actions; op; op = op->next) {
			tail = op;
			n++;
		}
		if (n > STACK_ACTIONS) {
			acts = malloc(n * sizeof *acts);
			if (!acts) return ENOMEM;
		}
		for (op = tail, i = 0; op; op = op->prev, i++) {
			acts[i] = (struct submilli_spawn_action){
				.op = op->cmd,
				.fd = op->fd,
				.newfd = op->fd,
				.oflag = op->oflag,
				.mode = op->mode,
			};
			switch (op->cmd) {
			case FDOP_DUP2:
				/* dup2(srcfd, fd) */
				acts[i].fd = op->srcfd;
				break;
			case FDOP_OPEN:
			case FDOP_CHDIR:
				acts[i].path = (uint64_t)(uintptr_t)op->path;
				break;
			}
		}
		args.actions = (uint64_t)(uintptr_t)acts;
		args.actions_len = n;
	}

	pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &cs);
	do r = __linux_sys_spawn((long)path, (long)argv, (long)envp, (long)&args);
	while (__builtin_expect(__submilli_syscall_again(r), 0));
	pthread_setcancelstate(cs, 0);

	if (acts != stack_acts) free(acts);
	if (r < 0) return -r;
	if (res) *res = r;
	return 0;
}
