use super::{timestamp, DAY, KEEP};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(in crate::admin) struct Policy {
    pub recent: usize,
    pub daily: usize,
    pub weekly: usize,
    pub monthly: usize,
    pub auto_upload: bool,
    pub remote_prune: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            recent: KEEP,
            daily: 0,
            weekly: 0,
            monthly: 0,
            auto_upload: false,
            remote_prune: false,
        }
    }
}

// ISO weeks start on Monday. Calendar selection is independent of the
// process timezone and handles leap years and variable month lengths.
fn month(time: i64) -> i64 {
    let date = fqapi_core::timeutil::format_unix(time);
    let year: i64 = date[..4].parse().expect("four digit year");
    let month: i64 = date[5..7].parse().expect("two digit month");
    year * 12 + month
}
fn week(day: i64) -> i64 {
    (day + 3).div_euclid(7)
}

impl Policy {
    // The import time says nothing about the age of the original data.
    pub(super) fn imports() -> Self {
        Self {
            recent: 2,
            ..Self::default()
        }
    }

    pub(super) fn valid(self) -> bool {
        (2..=30).contains(&self.recent)
            && self.daily <= 31
            && self.weekly <= 12
            && self.monthly <= 12
    }

    // Callers pass newest first, placing any protected rollback points first.
    // Do not let such a point replace the newest item in a calendar period.
    pub(super) fn expired<'a>(self, names: &[&'a str], now: i64) -> Vec<&'a str> {
        if !self.valid() {
            return vec![];
        }
        let mut kept: HashSet<_> = names.iter().copied().take(self.recent).collect();
        let mut sorted = names.to_vec();
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        let mut days = HashSet::new();
        let mut weeks = HashSet::new();
        let mut months = HashSet::new();
        let today = now / DAY;
        let current_month = month(now);
        for &name in &sorted {
            let Some(t) = timestamp(name) else {
                kept.insert(name);
                continue;
            };
            if t > now {
                kept.insert(name);
                continue;
            }
            let d = t / DAY;
            let daily = today - d < self.daily as i64 && days.insert(d);
            let weekly = week(today) - week(d) < self.weekly as i64 && weeks.insert(week(d));
            let monthly = self.monthly != 0 && {
                let m = month(t);
                current_month - m < self.monthly as i64 && months.insert(m)
            };
            if daily || weekly || monthly {
                kept.insert(name);
            }
        }
        sorted
            .into_iter()
            .rev()
            .filter(|s| !kept.contains(s))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rolling_utc_periods_include_newest_in_each_bucket_and_protected_source() {
        // 2024-04-01 Monday, 2024-03-31 Sunday, with February 29 in range.
        let now = 1711929600 + 3600;
        let offsets = [
            0,
            1,
            2,
            DAY,
            DAY + 1,
            2 * DAY,
            8 * DAY,
            32 * DAY,
            33 * DAY,
            70 * DAY,
        ];
        let names: Vec<_> = offsets
            .iter()
            .map(|n| format!("novel-{}000000000-auto-0123456789abcdef", now - n))
            .collect();
        let refs: Vec<_> = names.iter().map(String::as_str).collect();
        let p = Policy {
            recent: 2,
            daily: 3,
            weekly: 3,
            monthly: 3,
            ..Default::default()
        };
        assert_eq!(
            p.expired(&refs, now),
            vec![refs[9], refs[8], refs[4], refs[2]]
        );
        let mut protected = refs.clone();
        protected.swap(1, 9);
        assert_eq!(
            p.expired(&protected, now),
            vec![refs[8], refs[4], refs[2], refs[1]]
        );
        assert!(!Policy { recent: 1, ..p }.valid());
        assert_eq!(Policy::default().expired(&refs, now).len(), 3);
    }
}
