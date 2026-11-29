/* SPDX-License-Identifier: GPL-2.0-or-later */
#define _GNU_SOURCE
#include "lwan.h"
#include "cron.h"
#include <ctype.h>
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <sqlite3.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define OUT_CAP (64 * 1024) /* per-run output kept in the DB; the rest is dropped */
#define KEEP_RUNS 100       /* runs kept per task */

static const char *db_path = "tinycron.db";
static struct rlimit job_nofile; /* the fd limit jobs should see, saved before we lower ours */

__asm__(".section .rodata\n.global index_html\nindex_html:\n.incbin \"" INDEX_HTML_PATH "\"\n"
        ".global index_html_end\nindex_html_end:\n.byte 0\n.previous\n");
extern const char index_html[], index_html_end[];

/* ---- plugins ----
 * A plugin is <dir>/<name>.so, dir being one of the ':'-separated TINYCRON_PLUGINS directories (earlier ones win).
 * A task command "@name args" runs tc_main(argc, argv) from it, and "@name:job args" runs tc_job instead, so one
 * file can hold several jobs. argv[0] is the "name[:job]" written in the task, output goes to the run log and a
 * non-zero return fails the run. The server only lists filenames: the re-executed child (plugin_main) is the one
 * that dlopen()s, so libcurl and friends never load into the server. */
static const char *plugin_dirs(void) /* call once from main() before any thread starts */
{
    static char dirs[4096];
    if (!dirs[0]) {
        const char *e = getenv("TINYCRON_PLUGINS");
        if (e && *e) {
            snprintf(dirs, sizeof dirs, "%s", e);
        } else {
            char exe[PATH_MAX - 16]; /* room for "/plugins" */
            ssize_t n = readlink("/proc/self/exe", exe, sizeof exe - 1);
            exe[n < 0 ? 0 : n] = 0;
            char *slash = strrchr(exe, '/');
            if (slash)
                *slash = 0;
            snprintf(dirs, sizeof dirs, "%s/plugins", exe); /* default: next to the binary */
        }
    }
    return dirs;
}

static int ident_ok(const char *s) /* plugin names: [A-Za-z0-9_-], 1 to 40 chars */
{
    size_t n = strlen(s);
    if (!n || n > 40)
        return 0;
    for (; *s; s++)
        if (!isalnum((unsigned char)*s) && *s != '_' && *s != '-')
            return 0;
    return 1;
}

static int fn_ok(const char *s) /* function part of "@name:job": a C identifier suffix, 1 to 40 chars */
{
    size_t n = strlen(s);
    if (!n || n > 40)
        return 0;
    for (; *s; s++)
        if (!isalnum((unsigned char)*s) && *s != '_')
            return 0;
    return 1;
}

/* Path of the plugin called name in the first directory that has it. */
static int plugin_find(const char *name, char *out, size_t cap)
{
    char list[4096], *save = NULL;
    if (!ident_ok(name))
        return 0;
    snprintf(list, sizeof list, "%s", plugin_dirs());
    for (char *d = strtok_r(list, ":", &save); d; d = strtok_r(NULL, ":", &save)) {
        snprintf(out, cap, "%s/%s.so", d, name);
        if (access(out, R_OK) == 0)
            return 1;
    }
    return 0;
}

/* Child side: tell the parent which files this process mapped (the plugin and every library it pulled in). The kernel
 * reads those files whole and bills the page cache to the container, about 9 MB for libcurl plus OpenSSL, which is
 * what `docker stats` showed as memory. The parent drops them again once we have exited (evict_cached). */
static void list_mapped_files(int fd)
{
    char line[PATH_MAX + 128], last[PATH_MAX] = "";
    FILE *m = fopen("/proc/self/maps", "r");
    while (m && fgets(line, sizeof line, m)) {
        char *p = strchr(line, '/');
        if (!p)
            continue;
        p[strcspn(p, "\n")] = 0;
        if (strstr(p, " (deleted)") || !strcmp(p, last))
            continue;
        dprintf(fd, "%s\n", p);
        snprintf(last, sizeof last, "%s", p);
    }
    if (m)
        fclose(m);
    close(fd);
}

static int evict_target = -1;
static void list_at_exit(void) { list_mapped_files(evict_target); } /* also runs when the plugin calls exit() */

static int plugin_main(int argc, char **argv, int evict_fd)
{
    char so[PATH_MAX + 64], name[64], sym[96], *fn = "main";
    if (strlen(argv[0]) >= sizeof name) {
        fprintf(stderr, "ERROR: plugin name too long\n");
        return 127;
    }
    snprintf(name, sizeof name, "%s", argv[0]);
    char *colon = strchr(name, ':');
    if (colon) {
        *colon = 0;
        fn = colon + 1;
    }
    if (!fn_ok(fn)) {
        fprintf(stderr, "ERROR: bad function name in %s (use A-Z a-z 0-9 _)\n", argv[0]);
        return 127;
    }
    if (!plugin_find(name, so, sizeof so)) {
        fprintf(stderr, "ERROR: plugin %s not found in %s\n", name, plugin_dirs());
        return 127;
    }
    void *h = dlopen(so, RTLD_NOW);
    if (!h) {
        fprintf(stderr, "ERROR: cannot load plugin %s: %s\n", name, dlerror());
        return 127;
    }
    snprintf(sym, sizeof sym, "tc_%s", fn);
    int (*f)(int, char **) = (int (*)(int, char **))dlsym(h, sym);
    if (!f) {
        fprintf(stderr, "ERROR: plugin %s has no function %s\n", name, sym);
        return 127;
    }
    if (evict_fd >= 0) {
        evict_target = evict_fd;
        atexit(list_at_exit);
    }
    return f(argc, argv);
}

/* Why a "@name[:job]" task command cannot work, or NULL. The function itself is only checked when it runs. */
static const char *plugin_spec_error(const char *cmd)
{
    char spec[96], so[PATH_MAX + 64], *fn = "main";
    size_t n = strcspn(cmd + 1, " \t");
    if (n >= sizeof spec)
        return "plugin name too long";
    snprintf(spec, sizeof spec, "%.*s", (int)n, cmd + 1);
    char *colon = strchr(spec, ':');
    if (colon) {
        *colon = 0;
        fn = colon + 1;
    }
    if (!fn_ok(fn))
        return "function names use A-Z a-z 0-9 _ (1 to 40 characters)";
    if (!plugin_find(spec, so, sizeof so))
        return "no such plugin in the plugins directories";
    return NULL;
}

/* One sqlite connection per OS thread (lwan workers, scheduler, job threads). */
static __thread sqlite3 *tdb;

static sqlite3 *db(void)
{
    if (!tdb) {
        if (sqlite3_open(db_path, &tdb) != SQLITE_OK)
            lwan_log_critical("Cannot open %s: %s (code %d)", db_path, sqlite3_errmsg(tdb), sqlite3_extended_errcode(tdb));
        sqlite3_busy_timeout(tdb, 5000);
        /* The default write-ahead log grows to 4 MB (1000 pages) and stays there, and the kernel caches all of it:
         * that is what looked like "memory growing with every run". Checkpoint every 64 pages and truncate the log. */
        sqlite3_exec(tdb, "PRAGMA wal_autocheckpoint=64;PRAGMA journal_size_limit=262144;PRAGMA cache_size=-512", NULL, NULL,
                     NULL);
    }
    return tdb;
}

static sqlite3_stmt *prep(const char *sql)
{
    sqlite3_stmt *s = NULL;
    if (sqlite3_prepare_v2(db(), sql, -1, &s, NULL) != SQLITE_OK)
        lwan_log_error("sql: %s", sqlite3_errmsg(db()));
    return s;
}

/* ---- runner ---- */

struct job {
    sqlite3_int64 run_id, task_id;
    int timeout_s;
    char command[4096];
};

/* Parent side: drop the files a finished plugin run listed from the page cache. Pages that are still mapped, like
 * the ones this server uses, are skipped by the kernel, so only the plugin's libraries go. */
static void evict_cached(int fd)
{
    char b[32768], *save = NULL;
    size_t n = 0;
    ssize_t r;
    fcntl(fd, F_SETFL, O_NONBLOCK); /* a plugin that forked could still hold the write end open */
    while (n < sizeof b - 1 && (r = read(fd, b + n, sizeof b - 1 - n)) > 0)
        n += (size_t)r;
    b[n] = 0;
    close(fd);
    for (char *l = strtok_r(b, "\n", &save); l; l = strtok_r(NULL, "\n", &save)) {
        struct stat st;
        int f = open(l, O_RDONLY | O_NONBLOCK | O_NOCTTY | O_CLOEXEC);
        if (f < 0)
            continue;
        if (!fstat(f, &st) && S_ISREG(st.st_mode))
            posix_fadvise(f, 0, 0, POSIX_FADV_DONTNEED);
        close(f);
    }
}

static void *job_main(void *arg)
{
    struct job *j = arg;
    char *buf = malloc(OUT_CAP);
    size_t len = 0;
    int pfd[2], ev[2] = {-1, -1}, timed_out = 0, st = 0;
    struct timespec t0, t1;
    char *bi_argv[20] = {0}, bi_buf[sizeof j->command];

    if (j->command[0] == '@') { /* plugin: argv for the re-exec below */
        char *save = NULL;
        int n = 2;
        bi_argv[0] = "tinycron";
        bi_argv[1] = "--plugin-evict"; /* fd 3 is the list of mapped files for evict_cached() */
        snprintf(bi_buf, sizeof bi_buf, "%s", j->command + 1);
        for (char *t = strtok_r(bi_buf, " \t", &save); t && n < 19; t = strtok_r(NULL, " \t", &save))
            bi_argv[n++] = t;
    }
    clock_gettime(CLOCK_MONOTONIC, &t0);
    if (!buf || pipe2(pfd, O_CLOEXEC) < 0)
        goto done;
    if (bi_argv[2] && pipe2(ev, O_CLOEXEC) < 0)
        ev[0] = ev[1] = -1; /* just no eviction */
    pid_t pid = fork();
    if (pid < 0) {
        close(pfd[0]);
        close(pfd[1]);
        if (ev[0] >= 0)
            close(ev[0]), close(ev[1]);
        goto done;
    }
    if (pid == 0) { /* async-signal-safe calls only */
        setpgid(0, 0);
        int dn = open("/dev/null", O_RDONLY);
        dup2(dn, 0);
        dup2(pfd[1], 1);
        dup2(pfd[1], 2);
        if (ev[1] >= 0) {
            dup2(ev[1], 3);
            close_range(4, ~0U, 0); /* do not leak lwan's sockets or the DB */
        } else {
            close_range(3, ~0U, 0);
        }
        setrlimit(RLIMIT_NOFILE, &job_nofile);
        if (bi_argv[2])
            execv("/proc/self/exe", bi_argv);
        else
            execl("/bin/sh", "sh", "-c", j->command, (char *)NULL);
        _exit(127);
    }
    close(pfd[1]);
    if (ev[1] >= 0)
        close(ev[1]);
    for (;;) {
        clock_gettime(CLOCK_MONOTONIC, &t1);
        long left = j->timeout_s * 1000L - ((t1.tv_sec - t0.tv_sec) * 1000L + (t1.tv_nsec - t0.tv_nsec) / 1000000L);
        if (left <= 0) {
            timed_out = 1;
            break;
        }
        struct pollfd p = {.fd = pfd[0], .events = POLLIN};
        int r = poll(&p, 1, left > 60000 ? 60000 : (int)left);
        if (r < 0 && errno == EINTR)
            continue;
        if (r <= 0)
            continue;
        char tmp[4096];
        ssize_t n = read(pfd[0], tmp, sizeof tmp);
        if (n <= 0)
            break; /* EOF: every writer closed the pipe */
        size_t room = OUT_CAP - len, take = (size_t)n < room ? (size_t)n : room;
        memcpy(buf + len, tmp, take);
        len += take;
    }
    if (timed_out)
        kill(-pid, SIGKILL);
    close(pfd[0]);
    waitpid(pid, &st, 0);
    if (ev[0] >= 0)
        evict_cached(ev[0]);
done:;
    clock_gettime(CLOCK_MONOTONIC, &t1);
    long ms = (t1.tv_sec - t0.tv_sec) * 1000L + (t1.tv_nsec - t0.tv_nsec) / 1000000L;
    int code = WIFEXITED(st) ? WEXITSTATUS(st) : WIFSIGNALED(st) ? 128 + WTERMSIG(st) : -1;
    const char *status = timed_out ? "timeout" : code == 0 ? "ok" : "failed";

    sqlite3_stmt *s = prep("UPDATE runs SET duration_ms=?,exit_code=?,status=?,output=? WHERE id=?");
    if (s) {
        sqlite3_bind_int64(s, 1, ms);
        sqlite3_bind_int(s, 2, code);
        sqlite3_bind_text(s, 3, status, -1, SQLITE_STATIC);
        sqlite3_bind_text(s, 4, buf ? buf : "", (int)len, SQLITE_STATIC);
        sqlite3_bind_int64(s, 5, j->run_id);
        if (sqlite3_step(s) != SQLITE_DONE)
            fprintf(stderr, "run %lld: cannot save the result: %s (code %d)\n", (long long)j->run_id, sqlite3_errmsg(db()),
                    sqlite3_extended_errcode(db()));
        sqlite3_finalize(s);
    } else {
        fprintf(stderr, "run %lld: cannot prepare the result update\n", (long long)j->run_id);
    }
    s = prep("DELETE FROM runs WHERE task_id=? AND id NOT IN "
             "(SELECT id FROM runs WHERE task_id=? ORDER BY id DESC LIMIT ?)");
    if (s) {
        sqlite3_bind_int64(s, 1, j->task_id);
        sqlite3_bind_int64(s, 2, j->task_id);
        sqlite3_bind_int(s, 3, KEEP_RUNS);
        sqlite3_step(s);
        sqlite3_finalize(s);
    }
    free(buf);
    free(j);
    sqlite3_close(tdb);
    tdb = NULL;
    return NULL;
}

/* ---- queueing (web process) and running (runner process) ----
 * The web process never forks. lwan keeps client sockets registered in epoll, and a forked child holds copies of them
 * until it execs, so a stale event can make lwan close a descriptor that SQLite has since reused: runs stuck in
 * "running", "disk I/O error" and even a crash under concurrent runs. So the web process only queues a run, and a
 * runner process, forked at startup before any client socket exists, starts the queued runs and owns the scheduler. */

/* Queue a run. Returns the run id, 0 if the task already has a queued or running run, -1 if the task does not exist. */
static sqlite3_int64 queue_run(sqlite3_int64 task_id)
{
    sqlite3_int64 id = 0;
    sqlite3_stmt *s = prep("INSERT INTO runs(task_id,started_at,status,command) SELECT id,?2,'queued',command FROM tasks WHERE id=?1 "
                           "AND NOT EXISTS (SELECT 1 FROM runs WHERE task_id=?1 AND status IN ('queued','running'))");
    if (!s)
        return -1;
    sqlite3_bind_int64(s, 1, task_id);
    sqlite3_bind_int64(s, 2, time(NULL));
    sqlite3_step(s);
    sqlite3_finalize(s);
    if (sqlite3_changes(db()) > 0)
        return sqlite3_last_insert_rowid(db());
    s = prep("SELECT 1 FROM tasks WHERE id=?");
    if (!s)
        return -1;
    sqlite3_bind_int64(s, 1, task_id);
    id = sqlite3_step(s) == SQLITE_ROW ? 0 : -1;
    sqlite3_finalize(s);
    return id;
}

/* Runner: turn queued runs into running ones, one job thread each. */
static void dispatch_queued(void)
{
    struct job *jobs[64];
    int n = 0;
    sqlite3_stmt *s = prep("SELECT r.id,r.task_id,COALESCE(r.command,t.command),t.timeout_s FROM runs r JOIN tasks t ON t.id=r.task_id "
                           "WHERE r.status='queued' ORDER BY r.id LIMIT 64");
    while (s && sqlite3_step(s) == SQLITE_ROW) {
        struct job *j = calloc(1, sizeof *j);
        if (!j)
            break;
        j->run_id = sqlite3_column_int64(s, 0);
        j->task_id = sqlite3_column_int64(s, 1);
        snprintf(j->command, sizeof j->command, "%s", sqlite3_column_text(s, 2));
        j->timeout_s = sqlite3_column_int(s, 3);
        jobs[n++] = j;
    }
    sqlite3_finalize(s);

    for (int i = 0; i < n; i++) {
        struct job *j = jobs[i];
        s = prep("UPDATE runs SET status='running',started_at=? WHERE id=? AND status='queued'");
        sqlite3_bind_int64(s, 1, time(NULL));
        sqlite3_bind_int64(s, 2, j->run_id);
        sqlite3_step(s);
        sqlite3_finalize(s);
        if (sqlite3_changes(db()) == 0) { /* the task was deleted meanwhile */
            free(j);
            continue;
        }
        pthread_attr_t at;
        pthread_t th;
        pthread_attr_init(&at);
        pthread_attr_setstacksize(&at, 256 * 1024);
        pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED);
        if (pthread_create(&th, &at, job_main, j) != 0) {
            s = prep("UPDATE runs SET status='failed' WHERE id=?");
            sqlite3_bind_int64(s, 1, j->run_id);
            sqlite3_step(s);
            sqlite3_finalize(s);
            free(j);
        }
        pthread_attr_destroy(&at);
    }
}

/* Runner: queue a run of every enabled task whose schedule matches this minute. */
static void schedule_minute(time_t now)
{
    struct tm tm;
    sqlite3_int64 ids[1024]; /* shortcut: at most 1024 tasks fire per minute, raise if needed */
    int n = 0;
    localtime_r(&now, &tm);
    sqlite3_stmt *s = prep("SELECT id,cron FROM tasks WHERE enabled=1");
    while (s && sqlite3_step(s) == SQLITE_ROW && n < 1024) {
        struct cron c;
        if (cron_parse((const char *)sqlite3_column_text(s, 1), &c) == 0 && cron_match(&c, &tm))
            ids[n++] = sqlite3_column_int64(s, 0);
    }
    sqlite3_finalize(s);
    for (int i = 0; i < n; i++)
        queue_run(ids[i]);
}

static void runner_main(void)
{
    time_t minute = time(NULL) / 60;
    for (;;) {
        dispatch_queued();
        time_t now = time(NULL);
        if (now / 60 != minute) {
            minute = now / 60;
            schedule_minute(now);
        }
        usleep(200 * 1000);
    }
}

/* Docker secrets (Compose file secrets or Swarm) show up as files in /run/secrets/<name>. Expose each as the
 * environment variable <name>, so tasks and plugins read them like any other variable. A variable that is already
 * set wins. Called before the runner forks, so every job inherits them. Only names are logged, never values. */
static void load_secrets(void)
{
    const char *dir = getenv("TINYCRON_SECRETS") ? getenv("TINYCRON_SECRETS") : "/run/secrets";
    DIR *d = opendir(dir);
    struct dirent *e;
    while (d && (e = readdir(d))) {
        char path[PATH_MAX + 300], val[16384];
        struct stat st;
        const char *c = e->d_name;
        if (!isalpha((unsigned char)*c) && *c != '_')
            continue; /* also skips . and .. */
        for (; *c; c++)
            if (!isalnum((unsigned char)*c) && *c != '_')
                break;
        if (*c || getenv(e->d_name))
            continue;
        snprintf(path, sizeof path, "%s/%s", dir, e->d_name);
        int fd = open(path, O_RDONLY | O_NONBLOCK | O_NOCTTY | O_CLOEXEC);
        if (fd < 0)
            continue;
        ssize_t n = !fstat(fd, &st) && S_ISREG(st.st_mode) ? read(fd, val, sizeof val) : -1;
        close(fd);
        if (n < 0 || (size_t)n == sizeof val) {
            fprintf(stderr, "secret %s: unreadable or larger than %zu bytes, skipped\n", e->d_name, sizeof val - 1);
            continue;
        }
        while (n > 0 && (val[n - 1] == '\n' || val[n - 1] == '\r')) /* editors and `echo` add a final newline */
            n--;
        val[n] = 0;
        if (!memchr(val, 0, (size_t)n) && setenv(e->d_name, val, 0) == 0)
            fprintf(stderr, "secret %s loaded\n", e->d_name);
    }
    if (d)
        closedir(d);
}

static void on_sigterm(int sig) /* as PID 1 in a container we would otherwise ignore SIGTERM, and `docker stop` waits 10 s */
{
    (void)sig;
    _exit(0); /* SQLite is crash-safe and the runner dies with us (PDEATHSIG) */
}

static void *watch_runner(void *arg) /* web process: without its runner nothing would ever run, so let Docker restart us */
{
    int st;
    waitpid((pid_t)(intptr_t)arg, &st, 0);
    fprintf(stderr, "the runner process exited, stopping\n");
    _exit(1);
}

/* ---- HTTP API (form-encoded in, JSON out) ---- */

static void jstr(struct lwan_strbuf *b, const char *s)
{
    lwan_strbuf_append_char(b, '"');
    for (; s && *s; s++) {
        unsigned char c = (unsigned char)*s;
        if (c == '"' || c == '\\') {
            lwan_strbuf_append_char(b, '\\');
            lwan_strbuf_append_char(b, (char)c);
        } else if (c < 0x20) {
            lwan_strbuf_append_printf(b, "\\u%04x", c);
        } else {
            lwan_strbuf_append_char(b, (char)c);
        }
    }
    lwan_strbuf_append_char(b, '"');
}

static enum lwan_http_status fail(struct lwan_response *r, enum lwan_http_status code, const char *msg)
{
    lwan_strbuf_append_strz(r->buffer, "{\"error\":");
    jstr(r->buffer, msg);
    lwan_strbuf_append_char(r->buffer, '}');
    return code;
}

/* No login: access control is the network (Tailscale). This header is the CSRF guard: a web page in a
 * tailnet browser can send a form POST cross-origin, but not one carrying a custom header (no CORS preflight
 * answer). shortcut: does not stop DNS rebinding, put the service behind a fixed Tailscale name if that matters. */
static int authorized(struct lwan_request *r)
{
    const char *h = lwan_request_get_header(r, "X-Requested-With");
    return h && !strcmp(h, "tinycron");
}

static void list_tasks(struct lwan_strbuf *b)
{
    sqlite3_stmt *s = prep("SELECT t.id,t.name,t.cron,t.command,t.timeout_s,t.enabled,"
                           "(SELECT status FROM runs WHERE task_id=t.id ORDER BY id DESC LIMIT 1),"
                           "(SELECT started_at FROM runs WHERE task_id=t.id ORDER BY id DESC LIMIT 1) "
                           "FROM tasks t ORDER BY t.id");
    lwan_strbuf_append_char(b, '[');
    for (int i = 0; s && sqlite3_step(s) == SQLITE_ROW; i++) {
        lwan_strbuf_append_printf(b, "%s{\"id\":%lld,\"name\":", i ? "," : "", (long long)sqlite3_column_int64(s, 0));
        jstr(b, (const char *)sqlite3_column_text(s, 1));
        lwan_strbuf_append_strz(b, ",\"cron\":");
        jstr(b, (const char *)sqlite3_column_text(s, 2));
        lwan_strbuf_append_strz(b, ",\"command\":");
        jstr(b, (const char *)sqlite3_column_text(s, 3));
        lwan_strbuf_append_printf(b, ",\"timeout_s\":%d,\"enabled\":%d,\"last_status\":", sqlite3_column_int(s, 4),
                                  sqlite3_column_int(s, 5));
        jstr(b, (const char *)sqlite3_column_text(s, 6));
        lwan_strbuf_append_printf(b, ",\"last_run\":%lld}", (long long)sqlite3_column_int64(s, 7));
    }
    sqlite3_finalize(s);
    lwan_strbuf_append_char(b, ']');
}

static enum lwan_http_status save_task(struct lwan_request *rq, struct lwan_response *r, sqlite3_int64 id)
{
    const char *name = lwan_request_get_post_param(rq, "name");
    const char *cr = lwan_request_get_post_param(rq, "cron");
    const char *cmd = lwan_request_get_post_param(rq, "command");
    const char *to = lwan_request_get_post_param(rq, "timeout_s");
    const char *en = lwan_request_get_post_param(rq, "enabled");
    struct cron c;

    if (!name || !*name || strlen(name) > 200)
        return fail(r, HTTP_BAD_REQUEST, "name is required (max 200 chars)");
    if (!cr || cron_parse(cr, &c))
        return fail(r, HTTP_BAD_REQUEST, "cron must be 5 fields: minute hour day-of-month month day-of-week");
    if (!cmd || !*cmd || strlen(cmd) >= sizeof(((struct job *)0)->command))
        return fail(r, HTTP_BAD_REQUEST, "command is required (max 4095 chars)");
    if (cmd[0] == '@') {
        const char *why = plugin_spec_error(cmd);
        if (why)
            return fail(r, HTTP_BAD_REQUEST, why);
    }
    int timeout = to ? atoi(to) : 3600;
    if (timeout < 1 || timeout > 86400)
        return fail(r, HTTP_BAD_REQUEST, "timeout_s must be between 1 and 86400");

    sqlite3_stmt *s = id ? prep("UPDATE tasks SET name=?,cron=?,command=?,timeout_s=?,enabled=? WHERE id=?")
                         : prep("INSERT INTO tasks(name,cron,command,timeout_s,enabled) VALUES(?,?,?,?,?)");
    if (!s)
        return fail(r, HTTP_INTERNAL_ERROR, "database error");
    sqlite3_bind_text(s, 1, name, -1, SQLITE_STATIC);
    sqlite3_bind_text(s, 2, cr, -1, SQLITE_STATIC);
    sqlite3_bind_text(s, 3, cmd, -1, SQLITE_STATIC);
    sqlite3_bind_int(s, 4, timeout);
    sqlite3_bind_int(s, 5, en && en[0] == '1');
    if (id)
        sqlite3_bind_int64(s, 6, id);
    int rc = sqlite3_step(s);
    sqlite3_finalize(s);
    if (rc != SQLITE_DONE)
        return fail(r, HTTP_INTERNAL_ERROR, "database error");
    if (id && sqlite3_changes(db()) == 0)
        return fail(r, HTTP_NOT_FOUND, "no such task");
    lwan_strbuf_append_printf(r->buffer, "{\"id\":%lld}", (long long)(id ? id : sqlite3_last_insert_rowid(db())));
    return HTTP_OK;
}

static void list_runs(struct lwan_strbuf *b, sqlite3_int64 task_id)
{
    sqlite3_stmt *s = prep("SELECT id,started_at,duration_ms,exit_code,status FROM runs "
                           "WHERE task_id=? ORDER BY id DESC LIMIT 50");
    lwan_strbuf_append_char(b, '[');
    if (s)
        sqlite3_bind_int64(s, 1, task_id);
    for (int i = 0; s && sqlite3_step(s) == SQLITE_ROW; i++) {
        lwan_strbuf_append_printf(b, "%s{\"id\":%lld,\"started_at\":%lld,\"duration_ms\":%lld,\"exit_code\":%d,\"status\":",
                                  i ? "," : "", (long long)sqlite3_column_int64(s, 0),
                                  (long long)sqlite3_column_int64(s, 1), (long long)sqlite3_column_int64(s, 2),
                                  sqlite3_column_int(s, 3));
        jstr(b, (const char *)sqlite3_column_text(s, 4));
        lwan_strbuf_append_char(b, '}');
    }
    sqlite3_finalize(s);
    lwan_strbuf_append_char(b, ']');
}

static enum lwan_http_status get_run(struct lwan_response *r, sqlite3_int64 id)
{
    sqlite3_stmt *s = prep("SELECT id,task_id,started_at,duration_ms,exit_code,status,output,command FROM runs WHERE id=?");
    if (!s)
        return fail(r, HTTP_INTERNAL_ERROR, "database error");
    sqlite3_bind_int64(s, 1, id);
    if (sqlite3_step(s) != SQLITE_ROW) {
        sqlite3_finalize(s);
        return fail(r, HTTP_NOT_FOUND, "no such run");
    }
    lwan_strbuf_append_printf(r->buffer, "{\"id\":%lld,\"task_id\":%lld,\"started_at\":%lld,\"duration_ms\":%lld,"
                                         "\"exit_code\":%d,\"status\":",
                              (long long)sqlite3_column_int64(s, 0), (long long)sqlite3_column_int64(s, 1),
                              (long long)sqlite3_column_int64(s, 2), (long long)sqlite3_column_int64(s, 3),
                              sqlite3_column_int(s, 4));
    jstr(r->buffer, (const char *)sqlite3_column_text(s, 5));
    lwan_strbuf_append_strz(r->buffer, ",\"output\":");
    jstr(r->buffer, (const char *)sqlite3_column_text(s, 6));
    lwan_strbuf_append_strz(r->buffer, ",\"command\":"); /* null for runs recorded before commands were saved */
    if (sqlite3_column_type(s, 7) == SQLITE_NULL)
        lwan_strbuf_append_strz(r->buffer, "null");
    else
        jstr(r->buffer, (const char *)sqlite3_column_text(s, 7));
    lwan_strbuf_append_char(r->buffer, '}');
    sqlite3_finalize(s);
    return HTTP_OK;
}

static int last_plugin_dir(char *out, size_t cap);

static void plugins_json(struct lwan_strbuf *b)
{
    char list[4096], *save = NULL;
    int first = 1;
    snprintf(list, sizeof list, "%s", plugin_dirs());
    lwan_strbuf_append_strz(b, "{\"available\":[");
    for (char *d = strtok_r(list, ":", &save); d; d = strtok_r(NULL, ":", &save)) {
        struct dirent **ents;
        int n = scandir(d, &ents, NULL, alphasort);
        for (int i = 0; i < n; i++) {
            const char *f = ents[i]->d_name;
            size_t l = strlen(f);
            char base[64], here[PATH_MAX + 64], hit[PATH_MAX + 64];
            if (l > 3 && l - 3 < sizeof base && !strcmp(f + l - 3, ".so")) {
                memcpy(base, f, l - 3);
                base[l - 3] = 0;
                snprintf(here, sizeof here, "%s/%s", d, f);
                /* listed once, from the first directory that has it (the one a run would load) */
                if (plugin_find(base, hit, sizeof hit) && !strcmp(hit, here)) {
                    if (!first)
                        lwan_strbuf_append_char(b, ',');
                    first = 0;
                    jstr(b, base);
                }
            }
            free(ents[i]);
        }
        if (n >= 0)
            free(ents);
    }
    /* Uploaded plugins live in the last directory: those can be removed, and it decides whether uploading works. */
    char up[PATH_MAX];
    int can_upload = last_plugin_dir(up, sizeof up) && access(up, W_OK | X_OK) == 0;
    lwan_strbuf_append_strz(b, "],\"removable\":[");
    first = 1;
    struct dirent **ents;
    int n = can_upload ? scandir(up, &ents, NULL, alphasort) : -1;
    for (int i = 0; i < n; i++) {
        const char *f = ents[i]->d_name;
        size_t l = strlen(f);
        char base[64];
        if (l > 3 && l - 3 < sizeof base && !strcmp(f + l - 3, ".so")) {
            memcpy(base, f, l - 3);
            base[l - 3] = 0;
            if (ident_ok(base)) {
                if (!first)
                    lwan_strbuf_append_char(b, ',');
                first = 0;
                jstr(b, base);
            }
        }
        free(ents[i]);
    }
    if (n >= 0)
        free(ents);
    lwan_strbuf_append_printf(b, "],\"upload\":%s}", can_upload ? "true" : "false");
}

/* ---- plugin upload: the .so is the raw request body ---- */

#define UPLOAD_MAX (4u * 1024 * 1024) /* a plugin is a few tens of KB; this is only a sanity cap */
#if defined(__x86_64__)
#define ELF_MACHINE 62
#elif defined(__aarch64__)
#define ELF_MACHINE 183
#else
#define ELF_MACHINE 0 /* unknown architecture: the machine check is skipped */
#endif

/* Uploads go to the last directory of TINYCRON_PLUGINS: in the image that is /plugins (a volume), while the
 * shipped plugins sit in an earlier, read-only one. */
static int last_plugin_dir(char *out, size_t cap)
{
    const char *all = plugin_dirs(), *last = strrchr(all, ':');
    last = last ? last + 1 : all;
    if (!*last || strlen(last) >= cap)
        return 0;
    snprintf(out, cap, "%s", last);
    return 1;
}

/* A 64-bit little-endian ELF shared object built for this CPU: enough to refuse text files and other junk. The
 * real test, loading it, can only happen in the child that runs a task (the web process never dlopen()s). */
static int elf_shared_object_ok(const unsigned char *b, size_t n)
{
    if (n < 64 || memcmp(b, "\177ELF", 4) || b[4] != 2 || b[5] != 1)
        return 0;
    unsigned type = (unsigned)b[16] | (unsigned)b[17] << 8, machine = (unsigned)b[18] | (unsigned)b[19] << 8;
    return type == 3 && (!ELF_MACHINE || machine == ELF_MACHINE);
}

static enum lwan_http_status upload_plugin(struct lwan_request *rq, struct lwan_response *r, const char *name)
{
    const struct lwan_value *body = lwan_request_get_request_body(rq);
    char dir[PATH_MAX], dst[PATH_MAX + 64], tmp[PATH_MAX + 32], other[PATH_MAX + 64];

    if (!ident_ok(name))
        return fail(r, HTTP_BAD_REQUEST, "plugin names use A-Z a-z 0-9 _ - (1 to 40 characters)");
    if (!body || !body->len)
        return fail(r, HTTP_BAD_REQUEST, "send the .so file as the request body");
    if (body->len > UPLOAD_MAX)
        return fail(r, HTTP_TOO_LARGE, "the plugin is larger than 4 MB");
    if (!elf_shared_object_ok((const unsigned char *)body->value, body->len))
        return fail(r, HTTP_BAD_REQUEST, "not a 64-bit ELF shared object (.so) for this machine");
    if (!last_plugin_dir(dir, sizeof dir) || access(dir, W_OK | X_OK))
        return fail(r, HTTP_FORBIDDEN, "no writable plugins directory (the last entry of TINYCRON_PLUGINS)");
    snprintf(dst, sizeof dst, "%s/%s.so", dir, name);
    if (plugin_find(name, other, sizeof other) && strcmp(other, dst))
        return fail(r, HTTP_BAD_REQUEST, "a plugin with that name ships with tinycron and cannot be replaced");

    snprintf(tmp, sizeof tmp, "%s/.upload-XXXXXX", dir);
    int fd = mkostemp(tmp, O_CLOEXEC);
    if (fd < 0)
        return fail(r, HTTP_INTERNAL_ERROR, "cannot create a file in the plugins directory");
    size_t done = 0;
    while (done < body->len) {
        ssize_t w = write(fd, body->value + done, body->len - done);
        if (w <= 0 && errno != EINTR)
            break;
        if (w > 0)
            done += (size_t)w;
    }
    /* Written beside the target and renamed, so a task never loads a half-written file, and a run that has the old
     * file mapped keeps its own copy. */
    int ok = done == body->len && fchmod(fd, 0755) == 0 && fsync(fd) == 0;
    close(fd);
    if (!ok || rename(tmp, dst) != 0) {
        unlink(tmp);
        return fail(r, HTTP_INTERNAL_ERROR, "cannot write the plugin file");
    }
    lwan_strbuf_append_printf(r->buffer, "{\"ok\":true,\"name\":\"%s\",\"size\":%zu}", name, body->len);
    return HTTP_OK;
}

static enum lwan_http_status delete_plugin(struct lwan_response *r, const char *name)
{
    char dir[PATH_MAX], path[PATH_MAX + 64];
    if (!ident_ok(name))
        return fail(r, HTTP_BAD_REQUEST, "bad plugin name");
    if (!last_plugin_dir(dir, sizeof dir))
        return fail(r, HTTP_NOT_FOUND, "not an uploaded plugin");
    snprintf(path, sizeof path, "%s/%s.so", dir, name);
    if (unlink(path) != 0)
        return fail(r, errno == ENOENT ? HTTP_NOT_FOUND : HTTP_FORBIDDEN, "not an uploaded plugin, or not removable");
    lwan_strbuf_append_strz(r->buffer, "{\"ok\":true}");
    return HTTP_OK;
}

LWAN_HANDLER_ROUTE(api, "/api")
{
    response->mime_type = "application/json";
    request->flags |= RESPONSE_NO_EXPIRES; /* lwan defaults to "Expires: +1 week", which would freeze the UI */
    if (!authorized(request))
        return fail(response, HTTP_NOT_AUTHORIZED, "missing X-Requested-With header");

    const char *p = request->url.value;
    while (*p == '/')
        p++;
    int get = lwan_request_get_method(request) == REQUEST_METHOD_GET;
    int post = lwan_request_get_method(request) == REQUEST_METHOD_POST;
    char *end;

    if (!strcmp(p, "tasks")) {
        if (get) {
            list_tasks(response->buffer);
            return HTTP_OK;
        }
        return post ? save_task(request, response, 0) : fail(response, HTTP_NOT_ALLOWED, "method not allowed");
    }
    if (get && !strcmp(p, "plugins")) {
        plugins_json(response->buffer);
        return HTTP_OK;
    }
    if (post && !strncmp(p, "plugins/", 8)) {
        size_t n = strcspn(p + 8, "/");
        char name[64];
        if (n >= sizeof name)
            return fail(response, HTTP_BAD_REQUEST, "bad plugin name");
        snprintf(name, sizeof name, "%.*s", (int)n, p + 8);
        if (!p[8 + n])
            return upload_plugin(request, response, name);
        if (!strcmp(p + 8 + n, "/delete"))
            return delete_plugin(response, name);
        return fail(response, HTTP_NOT_FOUND, "unknown endpoint");
    }
    if (get && !strcmp(p, "info")) { /* lets the UI compute "next run" in the server's zone */
        time_t now = time(NULL);
        struct tm tm;
        localtime_r(&now, &tm);
        lwan_strbuf_append_printf(response->buffer, "{\"tz\":\"%s\",\"utc_offset_s\":%ld}", tm.tm_zone, tm.tm_gmtoff);
        return HTTP_OK;
    }
    if (!strncmp(p, "runs/", 5) && get) {
        sqlite3_int64 id = strtoll(p + 5, &end, 10);
        return *end || id <= 0 ? fail(response, HTTP_BAD_REQUEST, "bad run id") : get_run(response, id);
    }
    if (!strncmp(p, "tasks/", 6)) {
        sqlite3_int64 id = strtoll(p + 6, &end, 10);
        if (end == p + 6 || id <= 0)
            return fail(response, HTTP_BAD_REQUEST, "bad task id");
        if (get && !strcmp(end, "/runs")) {
            list_runs(response->buffer, id);
            return HTTP_OK;
        }
        if (post && !strcmp(end, "/update"))
            return save_task(request, response, id);
        if (post && !strcmp(end, "/delete")) {
            sqlite3_stmt *s = prep("DELETE FROM runs WHERE task_id=?");
            sqlite3_bind_int64(s, 1, id);
            sqlite3_step(s);
            sqlite3_finalize(s);
            s = prep("DELETE FROM tasks WHERE id=?");
            sqlite3_bind_int64(s, 1, id);
            sqlite3_step(s);
            sqlite3_finalize(s);
            lwan_strbuf_append_strz(response->buffer, "{\"ok\":true}");
            return HTTP_OK;
        }
        if (post && !strcmp(end, "/run")) {
            sqlite3_int64 run = queue_run(id);
            if (run < 0)
                return fail(response, HTTP_NOT_FOUND, "no such task");
            if (run == 0)
                return fail(response, HTTP_BAD_REQUEST, "task is already queued or running");
            lwan_strbuf_append_printf(response->buffer, "{\"run_id\":%lld}", (long long)run);
            return HTTP_OK;
        }
    }
    return fail(response, HTTP_NOT_FOUND, "unknown endpoint");
}

LWAN_HANDLER_ROUTE(index_page, "/")
{
    if (request->url.len)
        return HTTP_NOT_FOUND;
    response->mime_type = "text/html; charset=utf-8";
    request->flags |= RESPONSE_NO_EXPIRES;
    lwan_strbuf_set_static(response->buffer, index_html, (size_t)(index_html_end - index_html));
    return HTTP_OK;
}

int main(int argc, char **argv)
{
    if (argc >= 3 && (!strcmp(argv[1], "--plugin") || !strcmp(argv[1], "--plugin-evict"))) /* child of a "@name" task */
        return plugin_main(argc - 2, argv + 2, !strcmp(argv[1], "--plugin-evict") ? 3 : -1);
    plugin_dirs();
    load_secrets();
    if (getenv("TINYCRON_DB"))
        db_path = getenv("TINYCRON_DB");

    sqlite3 *d = db();
    sqlite3_exec(d, "PRAGMA journal_mode=WAL", NULL, NULL, NULL);
    if (sqlite3_exec(d,
                     "CREATE TABLE IF NOT EXISTS tasks(id INTEGER PRIMARY KEY, name TEXT NOT NULL, cron TEXT NOT NULL,"
                     " command TEXT NOT NULL, timeout_s INTEGER NOT NULL DEFAULT 3600, enabled INTEGER NOT NULL DEFAULT 1);"
                     "CREATE TABLE IF NOT EXISTS runs(id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL, started_at INTEGER NOT NULL,"
                     " duration_ms INTEGER, exit_code INTEGER, status TEXT NOT NULL, output TEXT, command TEXT);"
                     "CREATE INDEX IF NOT EXISTS runs_task ON runs(task_id,id);"
                     "UPDATE runs SET status='aborted' WHERE status IN ('running','queued');",
                     NULL, NULL, NULL) != SQLITE_OK) {
        fprintf(stderr, "schema: %s\n", sqlite3_errmsg(d));
        return 1;
    }

    /* Databases from before runs recorded their command get the column; older runs simply have none. */
    if (sqlite3_exec(d, "SELECT command FROM runs LIMIT 0", NULL, NULL, NULL) != SQLITE_OK)
        sqlite3_exec(d, "ALTER TABLE runs ADD COLUMN command TEXT", NULL, NULL, NULL);

    sqlite3_close(d); /* never carry an open SQLite connection across fork() */
    tdb = NULL;
    getrlimit(RLIMIT_NOFILE, &job_nofile); /* what jobs should see, saved before we lower ours below */
    pid_t web = getpid(); /* in a container this is 1, so "my parent is 1" cannot mean "my parent died" */
    pid_t runner = fork(); /* still single-threaded and without any client socket */
    if (runner < 0) {
        perror("fork");
        return 1;
    }
    if (runner == 0) {
        prctl(PR_SET_PDEATHSIG, SIGKILL); /* die with the web process */
        if (getppid() != web) /* the web process died before the prctl above took effect */
            _exit(0);
        runner_main();
        _exit(0);
    }
    signal(SIGTERM, on_sigterm);
    pthread_t th;
    pthread_create(&th, NULL, watch_runner, (void *)(intptr_t)runner);
    pthread_detach(th);

    /* lwan sizes a table from the fd limit when soft == hard (32 MB at 1M fds): lower the soft limit only. */
    struct rlimit lo = job_nofile;
    if (lo.rlim_cur > 1024) {
        lo.rlim_cur = 1024;
        setrlimit(RLIMIT_NOFILE, &lo);
    }

    struct lwan l;
    struct lwan_config cfg = *lwan_get_default_config();
    cfg.listener = (char *)(getenv("TINYCRON_LISTEN") ? getenv("TINYCRON_LISTEN") : "127.0.0.1:7172");
    cfg.n_threads = 2;              /* low memory footprint */
    cfg.max_post_data_size = UPLOAD_MAX + 64 * 1024; /* lwan's default of ~40 KB would refuse a plugin upload */
    cfg.max_file_descriptors = 1024; /* lwan sizes per-fd tables from this */
    lwan_init_with_config(&l, &cfg);
    lwan_detect_url_map(&l);
    lwan_main_loop(&l);
    lwan_shutdown(&l);
    return 0;
}
