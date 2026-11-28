/* SPDX-License-Identifier: GPL-2.0-or-later */
#pragma once
#include <stdint.h>
#include <time.h>

struct cron {
    uint64_t min, hour, dom, mon, dow;
    int dom_any, dow_any;
};

/* Parse a 5-field cron expression. Returns 0 on success, -1 on error. */
int cron_parse(const char *expr, struct cron *c);
/* Returns 1 if the broken-down local time matches. */
int cron_match(const struct cron *c, const struct tm *tm);
