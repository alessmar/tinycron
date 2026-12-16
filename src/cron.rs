// SPDX-License-Identifier: GPL-2.0-or-later
// 5-field cron expressions.

pub struct Cron {
    min: u64,
    hour: u64,
    dom: u64,
    mon: u64,
    dow: u64,
    dom_any: bool,
    dow_any: bool,
}

/// Field grammar: list of (* | N | N-M) with an optional /STEP each.
fn field(s: &str, lo: u32, hi: u32) -> Option<u64> {
    let num = |t: &str| t.parse::<u32>().ok().filter(|v| *v <= 1000);
    let mut mask = 0u64;
    for part in s.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, st)) => (r, num(st).filter(|v| *v >= 1)?),
            None => (part, 1),
        };
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (num(a)?, num(b)?)
        } else {
            let a = num(range)?;
            (a, a)
        };
        if a < lo || b > hi || a > b {
            return None;
        }
        for v in (a..=b).step_by(step as usize) {
            mask |= 1 << v;
        }
    }
    Some(mask)
}

pub fn parse(expr: &str) -> Option<Cron> {
    let f: Vec<&str> = expr.split([' ', '\t']).filter(|t| !t.is_empty()).collect();
    if f.len() != 5 || expr.len() >= 256 {
        return None;
    }
    let mut dow = field(f[4], 0, 7)?;
    if dow & 1 << 7 != 0 {
        dow |= 1; // 7 is Sunday too
    }
    Some(Cron {
        min: field(f[0], 0, 59)?,
        hour: field(f[1], 0, 23)?,
        dom: field(f[2], 1, 31)?,
        mon: field(f[3], 1, 12)?,
        dow,
        dom_any: f[2] == "*",
        dow_any: f[4] == "*",
    })
}

impl Cron {
    /// min 0-59, hour 0-23, mday 1-31, mon 1-12, wday 0-6 (Sunday 0), local time.
    pub fn matches(&self, min: u32, hour: u32, mday: u32, mon: u32, wday: u32) -> bool {
        if self.min >> min & 1 == 0 || self.hour >> hour & 1 == 0 || self.mon >> mon & 1 == 0 {
            return false;
        }
        let dom_ok = self.dom >> mday & 1 == 1;
        let dow_ok = self.dow >> wday & 1 == 1;
        // Vixie cron: when both day fields are restricted, either may match.
        if !self.dom_any && !self.dow_any { dom_ok || dow_ok } else { dom_ok && dow_ok }
    }
}

#[cfg(test)]
mod tests {
    use super::parse;

    fn m(e: &str, mi: u32, h: u32, d: u32, mo: u32, wd: u32) -> bool {
        parse(e).expect(e).matches(mi, h, d, mo, wd)
    }

    #[test]
    fn parse_and_match() {
        assert!(m("* * * * *", 3, 4, 5, 6, 1));
        assert!(m("*/15 * * * *", 45, 0, 1, 1, 0) && !m("*/15 * * * *", 44, 0, 1, 1, 0));
        assert!(m("55 7 * * *", 55, 7, 9, 9, 3) && !m("55 7 * * *", 55, 8, 9, 9, 3));
        assert!(m("0 9-17/4 * * 1-5", 0, 13, 9, 9, 3) && !m("0 9-17/4 * * 1-5", 0, 12, 9, 9, 3));
        assert!(!m("0 9 * * 1-5", 0, 9, 9, 9, 0));
        assert!(m("0 0 * * 7", 0, 0, 9, 9, 0));
        assert!(m("1,2,30 * * * *", 30, 0, 1, 1, 0) && !m("1,2,30 * * * *", 3, 0, 1, 1, 0));
        assert!(m("0 0 13 * 5", 0, 0, 13, 1, 2) && m("0 0 13 * 5", 0, 0, 14, 1, 5));
        for bad in ["* * * *", "* * * * * *", "60 * * * *", "*/0 * * * *", "5-1 * * * *", "a * * * *", "1, * * * *"] {
            assert!(parse(bad).is_none(), "{bad}");
        }
    }
}
