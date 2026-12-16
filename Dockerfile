# Every base image is pinned by its sha256 digest (the tag is kept for readability), so a build always uses exactly
# the same bases. Dependabot proposes digest updates; apt packages are the unpinned part, see the README.
#
# Runtime image: Google's distroless static base (CA bundle, time zone data, /etc/passwd with nobody, nsswitch.conf)
# plus glibc and exactly the shared libraries that tinycron and the plugins need, copied from the same Debian release
# they are built on (the Rust image and distroless Debian 12 are bookworm too), plus a static busybox for /bin/sh.
FROM rust:1-slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential cmake pkg-config libcurl4-openssl-dev libssl-dev libsqlite3-dev zlib1g-dev libbrotli-dev libdeflate-dev \
    && rm -rf /var/lib/apt/lists/*
COPY . /src
# The server from cargo (SQLite is compiled in), the plugins and their tests from CMake.
RUN cd /src && cargo test --release --locked && cargo build --release --locked
RUN cmake -S /src -B /build && cmake --build /build -j"$(nproc)" && cd /build && ctest --output-on-failure

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS rootfs
RUN apt-get update && apt-get install -y --no-install-recommends busybox-static libcurl4 libssl3 libsqlite3-0 libbrotli1 libdeflate0 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/tinycron /out/usr/local/bin/tinycron
COPY --from=build /build/plugins/ /out/usr/local/lib/tinycron/plugins/
RUN set -e; L=/out/lib/x86_64-linux-gnu; mkdir -p $L /out/lib64 /out/bin /out/tmp /out/data /out/plugins; \
    # glibc and every library tinycron and the plugins link to, the glibc modules that are only dlopen()ed, and the \
    # libraries the README promises to plugins (SQLite, zlib, brotli, libdeflate) \
    { for f in /out/usr/local/bin/tinycron /out/usr/local/lib/tinycron/plugins/*.so; do ldd "$f"; done | awk '/=> \//{print $3}'; \
      ls /lib/x86_64-linux-gnu/libnss_dns.so.2 /lib/x86_64-linux-gnu/libnss_files.so.2 \
         /lib/x86_64-linux-gnu/libresolv.so.2 /lib/x86_64-linux-gnu/libgcc_s.so.1 \
         /lib/x86_64-linux-gnu/libsqlite3.so.0 /lib/x86_64-linux-gnu/libz.so.1 /lib/x86_64-linux-gnu/libdeflate.so.0 \
         /lib/x86_64-linux-gnu/libbrotlicommon.so.1 /lib/x86_64-linux-gnu/libbrotlidec.so.1 /lib/x86_64-linux-gnu/libbrotlienc.so.1; } | sort -u | while read l; do cp -L "$l" $L/; done; \
    cp -L /lib64/ld-linux-x86-64.so.2 $L/; ln -s ../lib/x86_64-linux-gnu/ld-linux-x86-64.so.2 /out/lib64/ld-linux-x86-64.so.2; \
    cp /bin/busybox /out/bin/busybox; for a in $(/bin/busybox --list); do [ "$a" = busybox ] || ln -sf busybox /out/bin/$a; done; \
    chmod 1777 /out/tmp; chown 65534:65534 /out/data /out/plugins

FROM gcr.io/distroless/static-debian12@sha256:d75cdd72874d4790092fcb1b058493ecf6bb5bf2b2b897045b00ff01d91843f2
COPY --from=rootfs /out/ /
ENV TZ=Europe/Rome TINYCRON_DB=/data/tinycron.db TINYCRON_LISTEN=0.0.0.0:7172 TINYCRON_PLUGINS=/usr/local/lib/tinycron/plugins:/plugins
VOLUME /data /plugins
USER 65534:65534
EXPOSE 7172
CMD ["tinycron"]
