/* SPDX-License-Identifier: GPL-2.0-or-later */
#define _GNU_SOURCE
#include "cron.h"
#include <stdlib.h>
#include <string.h>

static int parse_num(const char **p, int *out)
{
    char *e;
    long v = strtol(*p, &e, 10);
    if (e == *p || v < 0 || v > 1000)
        return -1;
    *out = (int)v;
    *p = e;
    return 0;
}

/* Field grammar: list of (* | N | N-M) with an optional /STEP each. */
static int parse_field(const char *s, int lo, int hi, uint64_t *mask, int *any)
{
    const char *p = s;
    *mask = 0;
    if (any)
        *any = (s[0] == '*' && s[1] == '\0');
    for (;;) {
        int a, b, step = 1;
        if (*p == '*') {
            a = lo;
            b = hi;
            p++;
        } else {
            if (parse_num(&p, &a))
                return -1;
            b = a;
            if (*p == '-') {
                p++;
                if (parse_num(&p, &b))
                    return -1;
            }
        }
        if (*p == '/') {
            p++;
            if (parse_num(&p, &step) || step < 1)
                return -1;
        }
        if (a < lo || b > hi || a > b)
            return -1;
        for (int v = a; v <= b; v += step)
            *mask |= 1ULL << v;
        if (*p == ',') {
            p++;
            continue;
        }
        return *p == '\0' ? 0 : -1;
    }
}

int cron_parse(const char *expr, struct cron *c)
{
    char buf[256], *f[6], *save = NULL;
    int n = 0;

    if (strlen(expr) >= sizeof buf)
        return -1;
    strcpy(buf, expr);
    for (char *t = strtok_r(buf, " \t", &save); t; t = strtok_r(NULL, " \t", &save)) {
        if (n == 5)
            return -1;
        f[n++] = t;
    }
    if (n != 5)
        return -1;
    if (parse_field(f[0], 0, 59, &c->min, NULL) || parse_field(f[1], 0, 23, &c->hour, NULL) ||
        parse_field(f[2], 1, 31, &c->dom, &c->dom_any) || parse_field(f[3], 1, 12, &c->mon, NULL) ||
        parse_field(f[4], 0, 7, &c->dow, &c->dow_any))
        return -1;
    if (c->dow & (1ULL << 7)) /* 7 is Sunday too */
        c->dow |= 1;
    return 0;
}

int cron_match(const struct cron *c, const struct tm *tm)
{
    if (!(c->min >> tm->tm_min & 1) || !(c->hour >> tm->tm_hour & 1) || !(c->mon >> (tm->tm_mon + 1) & 1))
        return 0;
    int dom_ok = c->dom >> tm->tm_mday & 1;
    int dow_ok = c->dow >> tm->tm_wday & 1;
    /* Vixie cron: when both day fields are restricted, either may match. */
    if (!c->dom_any && !c->dow_any)
        return dom_ok || dow_ok;
    return dom_ok && dow_ok;
}
