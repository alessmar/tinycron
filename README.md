# tinycron

[![CI](https://github.com/alessmar/tinycron/actions/workflows/ci.yml/badge.svg)](https://github.com/alessmar/tinycron/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/alessmar/tinycron)](LICENSE)
![Docker image](https://img.shields.io/badge/docker%20image-~27%20MB-2496ED?logo=docker&logoColor=white)
![RAM](https://img.shields.io/badge/RAM-~5%20MB%20idle-success)

A small Cronicle-style scheduler: a web UI to create, edit, run and delete tasks and to read the output of
every run. C, [lwan](https://lwan.ws), SQLite. About 5 MB RSS at idle.

![tinycron: a scheduled task with its run history, output and the command each run executed](docs/screenshot.png)

*Demo data. The address shown is from the documentation range (203.0.113.0/24), not a real one.*

## Features

- Web UI to create, edit, pause, run and delete tasks, with a cron schedule, a timeout and a "next run" preview.
- Every run keeps its output, exit code, duration and the exact command it executed.
- Tasks are shell commands, or C plugins loaded on demand. Plugins can be uploaded from the UI.
- One static-ish binary, SQLite storage, about 5 MB of RSS at idle and a Docker image of about 27 MB.

## Run

There is no login: access control is the network. The port is published on the loopback address by default; bind it
to a private address you trust (a VPN or Tailscale address, say) with `BIND_ADDRESS`.

    docker run -d --name tinycron --restart unless-stopped \
      -p 127.0.0.1:7172:7172 -v tinycron-data:/data -v tinycron-plugins:/plugins ghcr.io/alessmar/tinycron:latest

The image is published to GitHub Container Registry on every push to `main` (`latest`) and on version tags.
To build it yourself, run `docker build -t tinycron .` and use `tinycron` as the image name.

With Docker Compose instead: `docker compose up -d --build`, or
`BIND_ADDRESS="$(tailscale ip -4)" docker compose up -d --build` to publish it on another address.

Open `http://127.0.0.1:7172` (or the address you bound). Anyone who can reach the port can run commands on the host,
so restrict it, for example with a firewall or a Tailscale ACL. The API requires an `X-Requested-With: tinycron`
header, which stops a web page open in a browser on the same network from posting tasks cross-origin.

| Env var | Default | Meaning |
|---|---|---|
| `TINYCRON_DB` | `tinycron.db` | SQLite file (tasks and run logs) |
| `TINYCRON_LISTEN` | `127.0.0.1:7172` | listen address (the image sets `0.0.0.0:7172`) |
| `TINYCRON_SECRETS` | `/run/secrets` | directory whose files become environment variables |
| `TINYCRON_PLUGINS` | `plugins/` next to the binary | plugin directories, separated by `:` (earlier ones win). The image uses the shipped directory plus `/plugins` |

## The image

About 27 MB, on Google's [distroless](https://github.com/GoogleContainerTools/distroless) `static-debian12` base. That
base only provides the CA bundle, time zone data, `/etc/passwd` with `nobody` (uid 65534) and `nsswitch.conf`. On top
of it the `Dockerfile` copies glibc 2.36 and exactly the shared libraries that `tinycron` and the shipped plugins link
to (an `ldd` loop in the `rootfs` stage), taken from the same Debian bookworm they are built on, plus a static busybox.
There is no package manager and no other userland. It runs as `nobody`.

- **Shell and tools:** `/bin/sh` is busybox `ash`, with 269 busybox applets (`awk`, `sed`, `grep`, `find`, `xargs`,
  `tar`, `gzip`, `xz`, `unzip`, `nc`, `ps`, `timeout`, `df`, `date` and so on; `busybox --list` shows all of them).
  Scripts that need `bash`, `perl`, `curl`, `jq` or `pkill`, or GNU-only options such as `grep -P` or `find -printf`,
  will not run as they are. Use a plugin, or add the tool: install its Debian package in the `rootfs` stage, copy the
  binary, and add it to the `ldd` loop (bash, curl, jq and pkill add about 6 MB together, perl about 9 MB).
- **`wget` does not verify TLS certificates** (busybox says so on every call). Do not send credentials with it. A
  plugin (libcurl with the CA bundle) does verify.
- **Plugin libraries:** a plugin can only link libraries that are in the image: glibc, libm, libcurl and its
  dependencies, OpenSSL, SQLite, zlib, brotli and libdeflate. To add another one, install its package in the `rootfs`
  stage; the same `ldd` loop copies what the binaries need.
- **Pinned bases:** every image used by the build is pinned by its sha256 digest (the tag is kept for readability):
  `debian:bookworm-slim` (the build stage and the stage that collects the libraries) and
  `gcr.io/distroless/static-debian12` (the final image) in the `Dockerfile`, and the BuildKit image that the CI's
  buildx runs in `.github/workflows/ci.yml`. Dependabot (`.github/dependabot.yml`) opens a weekly pull request when a
  digest moves, and the CI has to pass before it is merged. To update by hand:
  `docker buildx imagetools inspect debian:bookworm-slim` prints the new `Digest:` to paste in. The apt packages the
  `rootfs` stage installs (SQLite, libcurl and friends) are the part that is not pinned: they come from the pinned
  Debian image's repositories at build time, so rebuilding picks up Debian security updates.
- **Other bases:** distroless `base-debian12` plus the missing libraries came to about 37 MB, so `static` with only
  the needed glibc pieces is the smaller choice.

## Secrets

Plugins and tasks read credentials from environment variables. To keep them out of `docker run` flags, env files and
`docker inspect`, use Docker secrets: tinycron turns every file in `/run/secrets/` into an environment variable
named after the file, before any job starts (a variable that is already set wins). Values keep real newlines, so a PEM
key can be stored as an ordinary multi-line file, and one trailing newline is removed. Only the names are logged.

Docker Swarm is not needed: Compose mounts file-based secrets at `/run/secrets` on a plain engine. `docker secret
create` plus a service with `secrets:` works the same way and mounts them at the same place.

1. Put one file per variable in `secrets/` (ignored by Git; the file name is the variable name), for example an API
   token that a plugin or task needs:

       mkdir -p secrets && chmod 700 secrets
       printf '%s' 'the-token-value' > secrets/API_TOKEN
       chmod 444 secrets/*

   The container runs as `nobody` (uid 65534), which must be able to read the mounted files, hence mode 444. The `700`
   directory keeps other users of the host out. Compose does not support `uid`/`mode` for secrets outside Swarm.
2. Declare it in `docker-compose.override.yml` (Compose merges that file automatically; Git ignores it):

       services:
         tinycron:
           secrets: [API_TOKEN]
       secrets:
         API_TOKEN:
           file: ./secrets/API_TOKEN

3. Replace a container started with `docker run`, then start the Compose stack (it reuses the same data and plugin
   volumes, and warns that Compose did not create them, which is harmless):

       docker rm -f tinycron
       docker compose up -d --build

4. Check without printing the value: run a task with the command `echo "${#API_TOKEN} characters"`.

To add another secret, add its file and list it in both places of the override file. To change one, edit the file and
run `docker compose up -d --force-recreate`.

What this does not protect against: every task runs as the same user as the server, so anyone who can create a task
can read the secrets, for example with a task running `env` or `cat /run/secrets/*`. The network is the only access
control, so only keep secrets here that everyone who can reach the page may use.

Behaviour worth knowing:
- Cron uses the server's local time zone (`TZ`), 5 fields, `*`, lists, ranges and `/step`. When both day-of-month and day-of-week are set, either may match.
- Commands run with `/bin/sh -c`, which in the image is busybox `ash` (see "The image" below). A task never overlaps itself. On timeout the whole process group gets SIGKILL.
- Runs are started by a separate runner process, which `tinycron` forks at startup before the web server accepts any connection. "Run now" and the scheduler only queue a run (status `queued`), and the runner starts it within about 200 ms. The web process never forks, because forking from it corrupts its file descriptors under concurrent runs (lwan keeps client sockets in epoll, and a forked child holds copies of them until it execs). The runner dies with the web process, and the web process exits if the runner dies, so Docker restarts the pair.
- Each run keeps its first 64 KB of output. The last 100 runs per task are kept. Runs left "running" by a crash become "aborted" at startup.
- After a plugin run, the server asks the kernel to drop the plugin's libraries from the page cache. Without that, the first run of a plugin that uses libcurl and OpenSSL makes `docker stats` jump by about 15 MB of cached files that the container is billed for, and the cache is only released under memory pressure. The cost is re-reading those files from disk on each plugin run.
- Memory stays flat as runs accumulate. SQLite is configured to checkpoint every 64 pages and to truncate the write-ahead log to 256 KB (its default is a 4 MB log that the kernel keeps cached, which looks like memory growing with every run in `docker stats`). What remains is the data itself: up to 100 runs of 64 KB per task in the database file.

## Plugins

A plugin is a `.so` file that exports C functions named `tc_<job>` with the signature
`int tc_<job>(int argc, char **argv)`. A task whose command starts with `@` runs one of them:

| Task command | Runs |
|---|---|
| `@backup` | `tc_main` from `backup.so` |
| `@backup:db` | `tc_db` from `backup.so` |
| `@backup:files /srv /home` | `tc_files` from `backup.so`, with `/srv` and `/home` as arguments |

So one file can hold several jobs. The server only lists the files, so a new one shows up as a chip in the task
dialog without a restart. There is nothing to register. Saving a task checks that the file exists and that the
function name is well formed; whether the function exists is checked when the task runs, and a missing one fails the
run with `plugin backup has no function tc_db`.

Each run re-executes `tinycron` in a fresh process that loads the plugin. A crash or hang only fails that run, the
task timeout still applies, and the server never loads libcurl or OpenSSL (about 5 MB of RSS saved). Plugins are
native code with the server's privileges, so only install files you trust. That is no different from a task running
`sh -c`: anyone who can create tasks can already run any command.

Shipped plugin (it exports `tc_main`):
- `public_ip`: prints this host's public IP address, as reported by ifconfig.co.

Every `plugins/*.c` is built into `plugins/<name>.so` by CMake, so a source file dropped into `plugins/` is picked up
without editing any build file.

### Write a plugin

    #include <stdio.h>

    int tc_main(int argc, char **argv)            /* @hello */
    {
        printf("hello, %s\n", argc > 1 ? argv[1] : "world");
        return 0;
    }

    int tc_fail(int argc, char **argv)            /* @hello:fail */
    {
        (void)argc, (void)argv;
        fprintf(stderr, "failing on request\n");
        return 3;
    }

What a plugin can rely on:
- `argv[0]` is the spec written in the task (`hello`, `hello:fail`). `argv[1...]` are the words after it, split on
  spaces and tabs. There is no shell, so no quoting, globbing or `$VAR`.
- Standard output and standard error go to the same run log (the first 64 KB is kept). Both are block-buffered
  there, so lines can appear out of order and a crash loses unflushed text: call `fflush(stdout)` where order matters.
  The log is stored in the database and shown in the UI, so do not print secrets.
- The return value is the exit code: `0` is a success, anything else marks the run failed. A crash shows as
  `128 + signal`. When the task timeout expires the process group gets SIGKILL.
- stdin is `/dev/null`. The environment, working directory and user are the server's (in the image: the container
  environment, `/` and `nobody`). Calling `exit()` or leaking memory only affects that one run.
- The file is `<name>.so` with `name` made of `A-Z a-z 0-9 _ -` (1 to 40 characters). Function names are
  `tc_` plus `A-Z a-z 0-9 _` (1 to 40 characters). Only the functions you mean to run need to be exported.
- A plugin only needs libc plus whatever it links itself, from the libraries listed below. For anything else see
  "The image".

### Libraries available to plugins

These are the shared libraries in the image (Debian 12 bookworm builds, glibc 2.36). A plugin can link any of them.

| Library | Files | Use |
|---|---|---|
| glibc | `libc.so.6`, `libm.so.6`, `libresolv.so.2`, `libnss_dns.so.2`, `libnss_files.so.2`, `libgcc_s.so.1` | C runtime, math, DNS and hosts lookups |
| libcurl | `libcurl.so.4` | HTTP and HTTPS client, verifies certificates with the CA bundle |
| OpenSSL 3 | `libssl.so.3`, `libcrypto.so.3` | TLS, hashes, signatures, JWT |
| SQLite | `libsqlite3.so.0` | embedded database |
| zlib, brotli, libdeflate | `libz.so.1`, `libbrotlicommon.so.1`, `libbrotlidec.so.1`, `libbrotlienc.so.1`, `libdeflate.so.0` | compression |

libcurl also pulls in its own dependencies, which are in the image too and are not meant to be linked directly:
zstd, GnuTLS, nettle, hogweed, gmp, p11-kit, libtasn1, libidn2, libunistring, libffi, nghttp2, libssh2, libpsl, librtmp,
OpenLDAP (`libldap`, `liblber`), Kerberos (`libgssapi_krb5`, `libkrb5`, `libk5crypto`, `libkrb5support`,
`libcom_err`, `libkeyutils`) and `libsasl2`.

The build stage has the matching development headers for libcurl, OpenSSL, SQLite, zlib, brotli and libdeflate, so a
plugin placed in `plugins/` compiles in the image build. To build one elsewhere, use the same Debian release or link
statically.

Compile it for the machine that will run it:

    # native (to test on this host)
    gcc -shared -fPIC -o hello.so hello.c

    # for the container: use the image's own toolchain so glibc and libcurl match
    docker build --target build -t tinycron-build .
    docker run --rm --user "$(id -u):$(id -g)" -v "$PWD":/work tinycron-build \
      gcc -shared -fPIC -o /work/hello.so /work/hello.c        # add -lcurl, -lssl... as needed

To ship a plugin with the repo instead, put the source in `plugins/`. The build places the result in the `plugins/`
directory of the build tree, which the image copies.

### Upload a plugin

Open **Plugins** in the header, choose the `.so` file, check the name that is suggested from the file name, and press
Upload. The plugin shows up in the list as "uploaded" (with a remove button) and as a chip in the task dialog, ready to
use as `@name`. The same from a shell:

    curl -X POST -H 'X-Requested-With: tinycron' --data-binary @hello.so http://127.0.0.1:7172/api/plugins/hello
    curl -X POST -H 'X-Requested-With: tinycron' -d '' http://127.0.0.1:7172/api/plugins/hello/delete

Rules: the body must be a 64-bit ELF shared object for the machine the server runs on and at most 4 MB, and the name
uses `A-Z a-z 0-9 _ -` (1 to 40 characters). The file is written next to its destination and renamed into place, so a
run never loads a half-written plugin, and uploading the same name again replaces it. It goes to the last directory of
`TINYCRON_PLUGINS` (`/plugins` in the image, the volume), so it survives restarts and image updates. A plugin that
ships with tinycron cannot be replaced or removed this way. The server never loads the file itself, so a broken
plugin only shows up when a task runs it (`cannot load plugin ...` in that run's log).

Uploading code is not a new kind of access: a task already runs any shell command with the same privileges. But it is
code from whoever can reach the page, so the same advice applies: bind the port to a network you trust.

### Where to put it

| Setup | Put the `.so` in |
|---|---|
| Any setup | upload it in the UI (**Plugins**) or with the API call above |
| Docker, named volume | the `/plugins` directory, backed by the `tinycron-plugins` volume |
| Docker, host directory | any host directory mounted at `/plugins`, for example `-v "$PWD/plugins:/plugins:ro"` |
| Native binary | `plugins/` next to the `tinycron` binary, or any directories listed in `TINYCRON_PLUGINS` |

With the named volume (the `docker run` command above already creates and mounts it):

    docker cp hello.so tinycron:/plugins/hello.so     # nothing to restart: it appears in the task dialog
    docker exec tinycron rm /plugins/hello.so         # remove it again

The volume survives `docker rm` and image rebuilds, so plugins you add stay installed. Tasks are stored in the
database (`tinycron-data`), not in the volume, so they keep pointing at a plugin by name. The server looks in each `TINYCRON_PLUGINS` directory in order, and the
first match wins. The image lists the shipped directory before `/plugins`, so a plugin in the volume cannot replace
a shipped plugin such as `public_ip` by accident.

### Test it locally

1. Run it the way a task would, with no server and no database. `tinycron --plugin` is the entry point the server
   re-executes for every run, and the arguments are the task command without the `@`:

       TINYCRON_PLUGINS="$PWD" ./build/tinycron --plugin hello Alice
       TINYCRON_PLUGINS="$PWD" ./build/tinycron --plugin hello:fail; echo $?     # the exit code the run would get

   The same works in the image: `docker exec tinycron tinycron --plugin hello Alice`.

2. Run the whole path through a throwaway server:

       TINYCRON_PLUGINS="$PWD" TINYCRON_DB=/tmp/try.db TINYCRON_LISTEN=127.0.0.1:18080 ./build/tinycron &
       H='X-Requested-With: tinycron'; U=http://127.0.0.1:18080
       curl -s -H "$H" --data-urlencode 'name=try' -d 'cron=* * * * *&timeout_s=10' \
            --data-urlencode 'command=@hello Alice' $U/api/tasks                        # returns {"id":1}
       curl -s -H "$H" -X POST -d '' $U/api/tasks/1/run                                 # returns the run id
       curl -s -H "$H" $U/api/runs/1                                                    # status, exit code, output

   Or open the UI on that address and create the task there.

3. If a run fails with `cannot load plugin`, the message carries the reason from the dynamic loader. Check that the
   functions are exported with `nm -D hello.so | grep ' T tc_'`, and the libraries with `ldd hello.so`. An
   `undefined symbol` or a missing `GLIBC_2.xx` usually means the plugin was built on a different system than the
   one it runs on: rebuild it with the `docker run` command above. `has no function tc_x` means the name after the
   colon does not match an exported `tc_x`.

The image builds lwan with a one-line fix: lwan's `url_decode_full()` copies with `stpcpy()` over an overlapping
buffer (undefined behaviour), which corrupted short form values such as `@myip`. The Dockerfile patches it and fails
the build if the patch does not apply.

## Build and test without Docker

Build lwan first with the same fix as the Dockerfile, otherwise form values can be corrupted:

    sed -i 's|outptr = stpcpy(outptr, inptr);|{ size_t tail = strlen(inptr); memmove(outptr, inptr, tail + 1); outptr += tail; }|' <lwan src>/src/lib/lwan-request.c
    cmake -S <lwan src> -B <lwan build> -DCMAKE_BUILD_TYPE=Release && cmake --build <lwan build> --target lwan-static

Then build and test tinycron and its plugins (the plugins land in `build/plugins/`):

    cmake -S . -B build -DLWAN_SRC=<lwan src> -DLWAN_BUILD=<lwan build> && cmake --build build && ctest --test-dir build

## Tests

The Docker build compiles the code and runs the unit tests (`ctest`): the cron matcher, and any test you add as
`tests/test_*.c`. `tests/smoke.sh` then starts a built image and checks it end to end: the UI and the API, a task
running, its output and exit code, the command recorded for every run, timeouts, input validation, concurrent runs
(none stuck, no errors) and a clean `docker stop`. It needs `docker`, `curl` and `jq` and no outbound network:

    docker build -t tinycron . && tests/smoke.sh tinycron

GitHub Actions (`.github/workflows/ci.yml`) does this on every push and pull request.

## License

GPL-2.0-or-later, see `LICENSE`. tinycron links [lwan](https://lwan.ws) (GPL-2.0-or-later, by Leandro Pereira)
statically, so the binary and the Docker image are distributed under the same license. lwan is not included in this
repository: the `Dockerfile` fetches a pinned commit at build time.
