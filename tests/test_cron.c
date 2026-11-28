/* SPDX-License-Identifier: GPL-2.0-or-later */
#include "cron.h"
#include <assert.h>
#include <string.h>

static int m(const char *expr, int mi, int h, int d, int mo, int wd)
{
    struct cron c;
    struct tm tm;
    memset(&tm, 0, sizeof tm);
    tm.tm_min = mi, tm.tm_hour = h, tm.tm_mday = d, tm.tm_mon = mo - 1, tm.tm_wday = wd;
    assert(cron_parse(expr, &c) == 0);
    return cron_match(&c, &tm);
}

int main(void)
{
    struct cron c;
    assert(m("* * * * *", 3, 4, 5, 6, 1));
    assert(m("*/15 * * * *", 45, 0, 1, 1, 0) && !m("*/15 * * * *", 44, 0, 1, 1, 0));
    assert(m("55 7 * * *", 55, 7, 9, 9, 3) && !m("55 7 * * *", 55, 8, 9, 9, 3));
    assert(m("0 9-17/4 * * 1-5", 0, 13, 9, 9, 3) && !m("0 9-17/4 * * 1-5", 0, 12, 9, 9, 3));
    assert(!m("0 9 * * 1-5", 0, 9, 9, 9, 0));
    assert(m("0 0 * * 7", 0, 0, 9, 9, 0)); /* 7 == Sunday */
    assert(m("1,2,30 * * * *", 30, 0, 1, 1, 0) && !m("1,2,30 * * * *", 3, 0, 1, 1, 0));
    assert(m("0 0 13 * 5", 0, 0, 13, 1, 2) && m("0 0 13 * 5", 0, 0, 14, 1, 5)); /* dom OR dow */
    assert(cron_parse("* * * *", &c) == -1);
    assert(cron_parse("* * * * * *", &c) == -1);
    assert(cron_parse("60 * * * *", &c) == -1);
    assert(cron_parse("*/0 * * * *", &c) == -1);
    assert(cron_parse("5-1 * * * *", &c) == -1);
    assert(cron_parse("a * * * *", &c) == -1);
    return 0;
}
