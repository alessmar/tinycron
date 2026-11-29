# Every base image is pinned by its sha256 digest (the tag is kept for readability), so a build always uses exactly
# the same bases. Dependabot proposes digest updates; apt packages are the unpinned part, see the README.
#
# Runtime image: Google's distroless static base (CA bundle, time zone data, /etc/passwd with nobody, nsswitch.conf)
# plus glibc and exactly the shared libraries that tinycron and the plugins need, copied from the same Debian release
# they are built on (distroless Debian 12 is bookworm too), plus a static busybox for /bin/sh. See README, "The image".
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential cmake pkg-config git ca-certificates python3 \
      libsqlite3-dev libcurl4-openssl-dev libssl-dev zlib1g-dev libbrotli-dev libdeflate-dev \
    && rm -rf /var/lib/apt/lists/*
ARG LWAN_COMMIT=75709c9b0395451a47b6f49dd9cdd3abaffaccef
# lwan's url_decode_full() copies the tail of a form value with stpcpy() over an overlapping buffer (undefined
# behaviour): it turned "%40myip" into "@mpip". Replace it with memmove; the grep fails the build if the patch misses.
RUN git clone https://github.com/lpereira/lwan.git /lwan && git -C /lwan checkout ${LWAN_COMMIT} \
    && sed -i 's|outptr = stpcpy(outptr, inptr);|{ size_t tail = strlen(inptr); memmove(outptr, inptr, tail + 1); outptr += tail; }|' /lwan/src/lib/lwan-request.c \
    && grep -q 'memmove(outptr, inptr' /lwan/src/lib/lwan-request.c \
    && cmake -S /lwan -B /lwan/build -DCMAKE_BUILD_TYPE=Release -DMTUNE_NATIVE=OFF && cmake --build /lwan/build --target lwan-static -j"$(nproc)"
COPY . /src
RUN cmake -S /src -B /build -DLWAN_SRC=/lwan -DLWAN_BUILD=/lwan/build && cmake --build /build -j"$(nproc)" \
    && cd /build && ctest --output-on-failure

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS rootfs
RUN apt-get update && apt-get install -y --no-install-recommends busybox-static libsqlite3-0 libcurl4 libssl3 libbrotli1 libdeflate0 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /build/tinycron /out/usr/local/bin/tinycron
COPY --from=build /build/plugins/ /out/usr/local/lib/tinycron/plugins/
RUN set -e; L=/out/lib/x86_64-linux-gnu; mkdir -p $L /out/lib64 /out/bin /out/tmp /out/data /out/plugins; \
    # glibc and every library tinycron and the plugins link to, plus the glibc modules that are only dlopen()ed \
    { for f in /out/usr/local/bin/tinycron /out/usr/local/lib/tinycron/plugins/*.so; do ldd "$f"; done | awk '/=> \//{print $3}'; \
      ls /lib/x86_64-linux-gnu/libnss_dns.so.2 /lib/x86_64-linux-gnu/libnss_files.so.2 \
         /lib/x86_64-linux-gnu/libresolv.so.2 /lib/x86_64-linux-gnu/libgcc_s.so.1; } | sort -u | while read l; do cp -L "$l" $L/; done; \
    cp -L /lib64/ld-linux-x86-64.so.2 $L/; ln -s ../lib/x86_64-linux-gnu/ld-linux-x86-64.so.2 /out/lib64/ld-linux-x86-64.so.2; \
    cp /bin/busybox /out/bin/busybox; for a in $(/bin/busybox --list); do [ "$a" = busybox ] || ln -sf busybox /out/bin/$a; done; \
    chmod 1777 /out/tmp; chown 65534:65534 /out/data /out/plugins

# static-debian12 brings only the CA bundle, time zone data, /etc/passwd with nobody, and nsswitch.conf (2 MB).
FROM gcr.io/distroless/static-debian12@sha256:d75cdd72874d4790092fcb1b058493ecf6bb5bf2b2b897045b00ff01d91843f2
COPY --from=rootfs /out/ /
ENV TZ=Europe/Rome TINYCRON_DB=/data/tinycron.db TINYCRON_LISTEN=0.0.0.0:7172 TINYCRON_PLUGINS=/usr/local/lib/tinycron/plugins:/plugins
VOLUME /data /plugins
USER 65534:65534
EXPOSE 7172
CMD ["tinycron"]
