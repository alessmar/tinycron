/* SPDX-License-Identifier: GPL-2.0-or-later */
/* tinycron plugin: print this host's public IP address as seen by ifconfig.co.
 * Bind a name to it on the Plugins page and use the task command "@name". */
#include <curl/curl.h>
#include <stdio.h>
#include <string.h>

struct buf {
    char p[128];
    size_t n;
};

static size_t on_data(char *d, size_t sz, size_t nm, void *u)
{
    struct buf *b = u;
    size_t n = sz * nm;
    if (b->n + n >= sizeof b->p)
        return 0; /* an IP is short: anything bigger is not what we expect */
    memcpy(b->p + b->n, d, n);
    b->n += n;
    b->p[b->n] = 0;
    return n;
}

int tc_main(int argc, char **argv)
{
    (void)argc, (void)argv;
    struct buf b = {{0}, 0};
    long status = 0;
    curl_global_init(CURL_GLOBAL_DEFAULT);
    CURL *c = curl_easy_init();
    /* /ip answers with the bare address; ifconfig.co serves its web page to unknown user agents elsewhere. */
    curl_easy_setopt(c, CURLOPT_URL, "https://ifconfig.co/ip");
    curl_easy_setopt(c, CURLOPT_USERAGENT, "curl/8.0 tinycron");
    curl_easy_setopt(c, CURLOPT_WRITEFUNCTION, on_data);
    curl_easy_setopt(c, CURLOPT_WRITEDATA, &b);
    curl_easy_setopt(c, CURLOPT_TIMEOUT, 15L);
    CURLcode rc = curl_easy_perform(c);
    if (rc != CURLE_OK) {
        fprintf(stderr, "ERROR: request to ifconfig.co failed: %s\n", curl_easy_strerror(rc));
        return 1;
    }
    curl_easy_getinfo(c, CURLINFO_RESPONSE_CODE, &status);
    curl_easy_cleanup(c);
    b.p[strcspn(b.p, "\r\n")] = 0;
    if (status != 200 || !*b.p || strspn(b.p, "0123456789abcdefABCDEF.:") != strlen(b.p)) {
        fprintf(stderr, "ERROR: ifconfig.co returned HTTP %ld and no usable address\n", status);
        return 1;
    }
    puts(b.p);
    return 0;
}
