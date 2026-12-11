/* Test-only Darwin observer for the CLI launched by native_send_tmux_resolution_trace_red.
 * Emit one byte per metadata lookup of the three exact tmux sentinel paths. Leave calls,
 * return values and errno unchanged. No system tracing privileges or production hooks. */
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static void observe(const char *path) {
    const int saved = errno;
    const char *keys[] = {"TRACE_TMUX_PREFIX", "TRACE_TMUX_FIRST", "TRACE_TMUX_SUFFIX"};
    for (int i = 0; i < 3; ++i) {
        const char *wanted = getenv(keys[i]);
        if (wanted && path && strcmp(path, wanted) == 0) {
            const char event[] = {'\n', 't','m','u','x',':', (char)('0' + i), '\n'};
            (void)write(STDERR_FILENO, event, sizeof(event));
        }
    }
    errno = saved;
}
#define OBSERVE(sym, args, next) \
    static int count_##sym args { observe(p); return sym next; } \
    __attribute__((used,section("__DATA,__interpose"))) \
    static const struct { void *observer; void *original; } entry_##sym = \
        { (void *)count_##sym, (void *)sym }
OBSERVE(stat, (const char *p, struct stat *s), (p, s));
OBSERVE(lstat, (const char *p, struct stat *s), (p, s));
OBSERVE(fstatat, (int fd, const char *p, struct stat *s, int f), (fd, p, s, f));
OBSERVE(access, (const char *p, int m), (p, m));
