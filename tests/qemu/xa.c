/* Guest helper: xa get <path> <name> | list <path> | free <path> | link <path> */
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <unistd.h>
#include <sys/xattr.h>
#include <sys/statfs.h>
#include <dirent.h>
int main(int c, char **v) {
	char b[65536]; ssize_t n;
	if (c >= 4 && !strcmp(v[1], "get")) {
		n = getxattr(v[2], v[3], b, sizeof b);
		if (n < 0) printf("getxattr %s: errno=%d (%s)\n", v[3], errno, strerror(errno));
		else printf("getxattr %s: %zd bytes\n", v[3], n);
	} else if (c >= 3 && !strcmp(v[1], "list")) {
		n = listxattr(v[2], b, sizeof b);
		printf("listxattr: %zd\n", n);
		for (ssize_t i = 0; i < n; i += strlen(b + i) + 1) printf("  %s\n", b + i);
	} else if (c >= 3 && !strcmp(v[1], "free")) {
		struct statfs s; if (statfs(v[2], &s)) { perror("statfs"); return 1; }
		printf("statfs: blocks=%llu bfree=%llu\n", (unsigned long long)s.f_blocks, (unsigned long long)s.f_bfree);
	} else if (c >= 3 && !strcmp(v[1], "dir")) {
		DIR *d = opendir(v[2]); struct dirent *e; int n = 0;
		if (!d) { printf("opendir: errno=%d\n", errno); return 1; }
		for (;;) { errno = 0; e = readdir(d); if (!e) break; n++; }
		printf("readdir: %d entries, end errno=%d (%s)\n", n, errno, errno ? strerror(errno) : "clean");
	} else if (c >= 3 && !strcmp(v[1], "link")) {
		n = readlink(v[2], b, sizeof b - 1);
		if (n < 0) printf("readlink: errno=%d (%s)\n", errno, strerror(errno));
		else { b[n] = 0; printf("readlink: %zd bytes\n", n); }
	}
	return 0;
}
