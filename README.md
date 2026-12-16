# tinycron

[![CI](https://github.com/alessmar/tinycron/actions/workflows/ci.yml/badge.svg)](https://github.com/alessmar/tinycron/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/alessmar/tinycron)](LICENSE)
![Docker image](https://img.shields.io/badge/docker%20image-~18%20MB-2496ED?logo=docker&logoColor=white)
![RAM](https://img.shields.io/badge/RAM-~7%20MB%20idle-success)

A small Cronicle-style scheduler: a web UI to create, edit, run and delete tasks and to read the output of
every run. Rust ([axum](https://github.com/tokio-rs/axum)), SQLite, [Rhai](https://rhai.rs) script plugins. About 7 MB RSS at idle.

![tinycron: a scheduled task with its run history, output and the command each run executed](docs/screenshot.png)

*Demo data. The address shown is from the documentation range (203.0.113.0/24), not a real one.*

## Features

- Web UI to create, edit, pause, run and delete tasks, with a cron schedule, a timeout and a "next run" preview.
- Every run keeps its output, exit code, duration and the exact command it executed.
- Tasks are shell commands, or plugin functions written as [Rhai](https://rhai.rs) scripts. Plugins can be uploaded from the UI.
- One binary, SQLite storage, about 7 MB of RSS at idle and a Docker image of about 18 MB.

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

About 18 MB, on Google's [distroless](https://github.com/GoogleContainerTools/distroless) `static-debian12` base. That
base only provides the CA bundle, time zone data, `/etc/passwd` with `nobody` (uid 65534) and `nsswitch.conf`. On top
of it the `Dockerfile` copies glibc 2.36 and the few shared libraries `tinycron` links to (an `ldd` loop in the
`rootfs` stage), taken from the same Debian bookworm it is built on, plus a static busybox. SQLite and TLS (rustls)
are compiled into the binary.
There is no package manager and no other userland. It runs as `nobody`.

- **Shell and tools:** `/bin/sh` is busybox `ash`, with 269 busybox applets (`awk`, `sed`, `grep`, `find`, `xargs`,
  `tar`, `gzip`, `xz`, `unzip`, `nc`, `ps`, `timeout`, `df`, `date` and so on; `busybox --list` shows all of them).
  Scripts that need `bash`, `perl`, `curl`, `jq` or `pkill`, or GNU-only options such as `grep -P` or `find -printf`,
  will not run as they are. Use a script plugin, or add the tool: install its Debian package in the `rootfs` stage, copy the
  binary, and add it to the `ldd` loop (bash, curl, jq and pkill add about 6 MB together, perl about 9 MB).
- **`wget` does not verify TLS certificates** (busybox says so on every call). Do not send credentials with it. A
  script plugin's `http_get` does verify.
- **Pinned bases:** every image used by the build is pinned by its sha256 digest (the tag is kept for readability):
  `rust:1-slim-bookworm` (the build stage), `debian:bookworm-slim` (the stage that collects the libraries) and
  `gcr.io/distroless/static-debian12` (the final image) in the `Dockerfile`, and the BuildKit image that the CI's
  buildx runs in `.github/workflows/ci.yml`. Dependabot (`.github/dependabot.yml`) opens a weekly pull request when a
  digest moves, and the CI has to pass before it is merged. To update by hand:
  `docker buildx imagetools inspect debian:bookworm-slim` (or `rust:1-slim-bookworm`) prints the new `Digest:` to paste in. The apt package the
  `rootfs` stage installs (busybox) is the part that is not pinned: it comes from the pinned Debian image's
  repositories at build time, so rebuilding picks up Debian security updates.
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
- Runs are started by a runner thread. "Run now" and the scheduler only queue a run (status `queued`), and the runner starts it at once: a script plugin on its own thread, a shell command in its own child process. Every descriptor the server opens (sockets, the database) is close-on-exec, so a child holds none of them. A panic anywhere stops the whole process, so Docker restarts it rather than leaving a server whose runner is gone.
- Each run keeps its first 64 KB of output. The last 100 runs per task are kept. Runs left "running" by a crash become "aborted" at startup.
- Memory stays flat as runs accumulate. SQLite is configured to checkpoint every 64 pages and to truncate the write-ahead log to 256 KB (its default is a 4 MB log that the kernel keeps cached, which looks like memory growing with every run in `docker stats`). What remains is the data itself: up to 100 runs of 64 KB per task in the database file.

## Plugins

A plugin is a [Rhai](https://rhai.rs) script, `<name>.rhai`: a file of functions that tasks call by name. A task
whose command starts with `@` runs one function:

| Task command | Runs |
|---|---|
| `@backup` | `main` from `backup.rhai` |
| `@backup:db` | `db` from `backup.rhai` |
| `@backup:files /srv /home` | `files`, with `/srv` and `/home` as arguments |

So one file can hold several jobs. The server only lists the files, so a new one shows up as a chip in the task
dialog without a restart. There is nothing to register. Saving a task compiles the script and checks that the
function exists.

A script can only do what the functions below allow: it has no file, process or socket access of its own. Its HTTP
calls and email still go out with the server's network access and see its secrets through `env`, so only install
scripts you trust.

Shipped plugin:
- `public_ip` (`main`): prints this host's public IP address, as reported by ifconfig.co.

### Write a plugin

    // hello.rhai
    fn main(args) {                       // @hello Alice
        print("hello, " + (if args.is_empty() { "world" } else { args[0] }));
    }

    fn ip() {                             // @hello:ip
        let r = http_get("https://ifconfig.co/ip");
        if r.status != 200 { throw "ifconfig.co answered HTTP " + r.status; }
        print(r.body);
    }

A script runs inside the server, on the run's own thread: there is nothing to compile, and it costs no extra process.
Rhai is memory safe, so a script cannot crash the server, and the task timeout stops it between two operations.

- A function takes no parameter or one, `args`: the words after the plugin name, as an array of strings. There is no
  shell, so no quoting, globbing or `$VAR`.
- The return value is the exit code: nothing or `true` is a success (0), `false` is 1, an integer is itself.
  `throw "message"` fails the run and puts the message in its log. A run stopped by its timeout gets 137.
- `print` (and `debug`) write a line to the run log (the first 64 KB is kept). Do not print secrets.
- Strings, arrays and maps are capped at 8 MB and a million items, so a runaway script fails instead of eating memory.

Functions tinycron adds to Rhai:

| Function | Returns |
|---|---|
| `env(name)` | the environment variable (Docker secrets included, see "Secrets"), or `()` if unset |
| `http_get(url)`, `http_get(url, headers)` | `#{ status, body }`; any status is returned, the script decides what is an error |
| `http_post(url, body)`, `http_post(url, body, headers)` | the same, for a POST with a string body; headers is a map such as `#{ "Content-Type": "application/json" }` |
| `parse_json(text)`, `to_json(value)` | a Rhai value from JSON text, and JSON text from a value |
| `jwt_sign(header, claims, key)` | a signed JWT: ES256 with an ECDSA P-256 key, EdDSA with an Ed25519 key (PEM, or base64 of the 32 or 64 key bytes); `alg` is set from the key |
| `html_select(html, css)` | every element matching a CSS selector, in document order, as `#{ tag, text, lines, html, attrs }`: `text` has its white space collapsed, `lines` is its text split at line breaks, `html` is the inner HTML (select inside it again) and `attrs` its attributes |
| `url_join(base, href)` | `href` resolved against `base`, as a browser does for a link |
| `smtp_send(#{ host, port, user, password, from, to, subject, text, html })` | the number of recipients; STARTTLS is required, `port` defaults to 587 and `user` to the address in `from`, `to` is a string (commas allowed) or an array, and `text`, `html` or both make the body |
| `random_hex(n)` | `n` random bytes as hex, for nonces |
| `unix_time()` | seconds since 1970 |
| `local_time(format)` | the current time in the server's zone (`TZ`), formatted with `strftime` codes such as `"%d/%m/%Y %H:%M"` |

HTTP calls and email verify TLS certificates and give up when the task's timeout is reached.

### Upload a plugin

Open **Plugins** in the header, choose the `.rhai` file, check the name that is suggested from the file name, and press
Upload. The plugin shows up in the list as "uploaded" (with a remove button) and as a chip in the task dialog, ready to
use as `@name`. The same from a shell:

    curl -X POST -H 'X-Requested-With: tinycron' --data-binary @hello.rhai http://127.0.0.1:7172/api/plugins/hello
    curl -X POST -H 'X-Requested-With: tinycron' -d '' http://127.0.0.1:7172/api/plugins/hello/delete

Rules: the body must be a Rhai script that compiles and defines at least one function, at most 4 MB, and the name
uses `A-Z a-z 0-9 _ -` (1 to 40 characters). The file is written next to its destination and renamed into place, so
a run never reads a half-written plugin, and uploading the same name again replaces it. It goes to the last directory of
`TINYCRON_PLUGINS` (`/plugins` in the image, the volume), so it survives restarts and image updates. A plugin that
ships with tinycron cannot be replaced or removed this way.

Anyone who can reach the page can upload a script, and create a task that runs any shell command, so bind the port to
a network you trust.

### Where to put it

| Setup | Put the `.rhai` in |
|---|---|
| Any setup | upload it in the UI (**Plugins**) or with the API call above |
| Docker, named volume | the `/plugins` directory, backed by the `tinycron-plugins` volume |
| Docker, host directory | any host directory mounted at `/plugins`, for example `-v "$PWD/plugins:/plugins:ro"` |
| Native binary | `plugins/` next to the `tinycron` binary, or any directories listed in `TINYCRON_PLUGINS` |

With the named volume (the `docker run` command above already creates and mounts it):

    docker cp hello.rhai tinycron:/plugins/hello.rhai     # nothing to restart: it appears in the task dialog
    docker exec tinycron rm /plugins/hello.rhai           # remove it again

The volume survives `docker rm` and image rebuilds, so plugins you add stay installed. Tasks are stored in the
database (`tinycron-data`), not in the volume, so they keep pointing at a plugin by name. The server looks in each `TINYCRON_PLUGINS` directory in order, and the
first match wins. The image lists the shipped directory before `/plugins`, so a plugin in the volume cannot replace
a shipped plugin such as `public_ip` by accident.

### Test it locally

1. Run it the way a task would, with no server and no database. The arguments of `tinycron --plugin` are the task
   command without the `@`:

       TINYCRON_PLUGINS="$PWD" ./target/release/tinycron --plugin hello Alice
       TINYCRON_PLUGINS="$PWD" ./target/release/tinycron --plugin hello:ip; echo $?     # the exit code the run would get

   The same works in the image: `docker exec tinycron tinycron --plugin hello Alice`.

2. Run the whole path through a throwaway server:

       TINYCRON_PLUGINS="$PWD" TINYCRON_DB=/tmp/try.db TINYCRON_LISTEN=127.0.0.1:18080 ./target/release/tinycron &
       H='X-Requested-With: tinycron'; U=http://127.0.0.1:18080
       curl -s -H "$H" --data-urlencode 'name=try' -d 'cron=* * * * *&timeout_s=10' \
            --data-urlencode 'command=@hello Alice' $U/api/tasks                        # returns {"id":1}
       curl -s -H "$H" -X POST -d '' $U/api/tasks/1/run                                 # returns the run id
       curl -s -H "$H" $U/api/runs/1                                                    # status, exit code, output

   Or open the UI on that address and create the task there.

## Build and test without Docker

It needs a Rust toolchain (cargo) and a C compiler; SQLite and TLS are compiled in.

    cargo test --release && cargo build --release      # target/release/tinycron

Point the server at the shipped scripts with `TINYCRON_PLUGINS="$PWD/plugins"`.

## Tests

The Docker build compiles the code and runs the unit tests with `cargo test`: the cron matcher, the script runner
and its functions, JWT signing and building email. `tests/smoke.sh` then starts a built image and checks it end to end: the UI and the API, a task
running, its output and exit code, script plugins and uploads, the command recorded for every run, timeouts, input validation, concurrent runs
(none stuck, no errors) and a clean `docker stop`. It needs `docker`, `curl` and `jq` and no outbound network:

    docker build -t tinycron . && tests/smoke.sh tinycron

GitHub Actions (`.github/workflows/ci.yml`) does this on every push and pull request.

## License

GPL-2.0-or-later, see `LICENSE`. The Rust crates it builds on (axum, tokio, serde, rusqlite with SQLite, Rhai, ureq, lettre, scraper) are under
MIT, Apache-2.0, ISC or public domain terms, which allow that.
