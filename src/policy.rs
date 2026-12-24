//! Abuse controls. Without a policy any project key is accepted, within the default storage
//! budgets.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;

pub const DEFAULT_STORAGE_BUDGET_BYTES: u64 = 5 << 30;
pub const DEFAULT_PROJECT_BUDGET_BYTES: u64 = 1 << 30;
pub const DEFAULT_DAILY_BYTES_PER_ADDRESS: u64 = 100 << 20;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// When set, only these project keys are accepted.
    pub projects: Option<HashMap<String, Project>>,
    /// Reports accepted per minute for one project key from one address.
    pub rate_per_minute: Option<u32>,
    /// Bytes kept across all projects, reports plus attachments; past it new reports are refused.
    #[serde(default = "default_storage_budget")]
    pub storage_budget_bytes: u64,
    /// The same limit for each project, unless the project sets its own.
    #[serde(default = "default_project_budget")]
    pub project_budget_bytes: u64,
    /// Bytes stored in 24 hours for one project from one address.
    #[serde(default = "default_daily_bytes")]
    pub daily_bytes_per_address: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            projects: None,
            rate_per_minute: None,
            storage_budget_bytes: DEFAULT_STORAGE_BUDGET_BYTES,
            project_budget_bytes: DEFAULT_PROJECT_BUDGET_BYTES,
            daily_bytes_per_address: DEFAULT_DAILY_BYTES_PER_ADDRESS,
        }
    }
}

const fn default_storage_budget() -> u64 {
    DEFAULT_STORAGE_BUDGET_BYTES
}

const fn default_project_budget() -> u64 {
    DEFAULT_PROJECT_BUDGET_BYTES
}

const fn default_daily_bytes() -> u64 {
    DEFAULT_DAILY_BYTES_PER_ADDRESS
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    /// When not empty, the request `Origin` must be one of these.
    #[serde(default)]
    pub origins: Vec<String>,
    pub storage_budget_bytes: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Denied {
    UnknownProject,
    Origin,
}

impl Policy {
    pub fn parse(json: Option<&str>) -> serde_json::Result<Self> {
        json.filter(|s| !s.trim().is_empty())
            .map_or_else(|| Ok(Self::default()), serde_json::from_str)
    }

    pub fn admit(&self, project: &str, origin: Option<&str>) -> Result<(), Denied> {
        let Some(projects) = &self.projects else { return Ok(()) };
        let rules = projects.get(project).ok_or(Denied::UnknownProject)?;
        if rules.origins.is_empty() || origin.is_some_and(|o| rules.origins.iter().any(|a| a == o))
        {
            Ok(())
        } else {
            Err(Denied::Origin)
        }
    }

    #[must_use]
    pub fn project_budget(&self, project: &str) -> u64 {
        self.projects
            .as_ref()
            .and_then(|projects| projects.get(project)?.storage_budget_bytes)
            .unwrap_or(self.project_budget_bytes)
    }
}

/// The bucket of an address: IPv6 hosts usually own a whole /64.
#[must_use]
pub fn rate_key(address: &str) -> String {
    match parse_address(address) {
        Some(IpAddr::V6(ip)) => format!("{}/64", network(ip, 64)),
        Some(IpAddr::V4(ip)) => ip.to_string(),
        None => address.chars().take(64).collect(),
    }
}

fn parse_address(address: &str) -> Option<IpAddr> {
    address.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}

fn network(ip: Ipv6Addr, bits: u32) -> Ipv6Addr {
    Ipv6Addr::from(u128::from(ip) & (u128::MAX << (128 - bits)))
}

/// One customer may be given a whole /48, which holds 65,536 /64s; together they get this many
/// times the limit of one.
const SHARE_OF_48: u64 = 4;

fn buckets(project: &str, address: &str, limit: u64) -> Vec<(String, u64)> {
    let mut buckets = vec![(format!("{project} {}", rate_key(address)), limit)];
    if let Some(IpAddr::V6(ip)) = parse_address(address) {
        let wide = format!("{project} {}/48", network(ip, 48));
        buckets.push((wide, limit.saturating_mul(SHARE_OF_48)));
    }
    buckets
}

pub const MINUTE: Duration = Duration::from_secs(60);
pub const DAY: Duration = Duration::from_hours(24);
const TRACKED: usize = 10_000;

type Counts = HashMap<String, (Instant, u64)>;

/// Counts per project and address over a window that starts with the first use.
pub struct Limiter {
    window: Duration,
    counts: Mutex<Counts>,
}

impl Limiter {
    #[must_use]
    pub fn new(window: Duration) -> Self {
        Self { window, counts: Mutex::default() }
    }

    fn counts(&self) -> MutexGuard<'_, Counts> {
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts `amount`, or answers how long to wait when that would go past the limit.
    pub fn take(
        &self,
        limit: Option<u64>,
        project: &str,
        address: &str,
        amount: u64,
    ) -> Result<(), Duration> {
        let Some(limit) = limit else { return Ok(()) };
        let now = Instant::now();
        let buckets = buckets(project, address, limit);
        let mut counts = self.counts();
        for (key, limit) in &buckets {
            let (start, used) = counts
                .get(key)
                .copied()
                .filter(|(start, _)| now.duration_since(*start) < self.window)
                .unwrap_or((now, 0));
            if used.saturating_add(amount) > *limit {
                return Err(self.window.saturating_sub(now.duration_since(start)));
            }
        }
        for (key, _) in buckets {
            if !counts.contains_key(&key) {
                self.make_room(&mut counts, now);
            }
            let (start, used) = counts.entry(key).or_insert((now, 0));
            if now.duration_since(*start) >= self.window {
                (*start, *used) = (now, 0);
            }
            *used = used.saturating_add(amount);
        }
        Ok(())
    }

    /// Gives back what [`Self::take`] counted for a report that was not kept.
    pub fn give_back(&self, project: &str, address: &str, amount: u64) {
        let mut counts = self.counts();
        for (key, _) in buckets(project, address, 0) {
            if let Some((_, used)) = counts.get_mut(&key) {
                *used = used.saturating_sub(amount);
            }
        }
    }

    /// Drops the smallest count when full, so flooding the map with new addresses neither grows it
    /// nor makes it forget a heavy sender.
    fn make_room(&self, counts: &mut Counts, now: Instant) {
        if counts.len() < TRACKED {
            return;
        }
        counts.retain(|_, (start, _)| now.duration_since(*start) < self.window);
        if counts.len() >= TRACKED {
            let smallest = counts
                .iter()
                .min_by_key(|(_, (start, used))| (*used, *start))
                .map(|(key, _)| key.clone());
            if let Some(key) = smallest {
                counts.remove(&key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{DAY, Denied, Limiter, MINUTE, Policy, TRACKED, rate_key};

    #[test]
    fn no_policy_accepts_everything() {
        let policy = Policy::parse(None).unwrap();
        assert_eq!(policy.admit("anything", None), Ok(()));
        let rate = policy.rate_per_minute.map(u64::from);
        assert!(Limiter::new(MINUTE).take(rate, "anything", "1.2.3.4", 1).is_ok());
    }

    #[test]
    fn listed_projects_and_origins_are_enforced() {
        let policy = Policy::parse(Some(
            r#"{"projects":{"shop":{"origins":["https://shop.example"]},"open":{}}}"#,
        ))
        .unwrap();
        assert_eq!(policy.admit("shop", Some("https://shop.example")), Ok(()));
        assert_eq!(policy.admit("shop", Some("https://evil.example")), Err(Denied::Origin));
        assert_eq!(policy.admit("shop", None), Err(Denied::Origin));
        assert_eq!(policy.admit("open", None), Ok(()));
        assert_eq!(policy.admit("other", None), Err(Denied::UnknownProject));
    }

    #[test]
    fn the_limiter_counts_per_project_and_address() {
        let limiter = Limiter::new(MINUTE);
        assert!(limiter.take(Some(2), "shop", "1.2.3.4", 1).is_ok());
        assert!(limiter.take(Some(2), "shop", "1.2.3.4", 1).is_ok());
        let wait = limiter.take(Some(2), "shop", "1.2.3.4", 1).unwrap_err();
        assert!(wait > Duration::from_secs(50) && wait <= MINUTE, "{wait:?}");
        assert!(limiter.take(Some(2), "shop", "5.6.7.8", 1).is_ok());
        assert!(limiter.take(Some(2), "docs", "1.2.3.4", 1).is_ok());
    }

    #[test]
    fn a_window_starts_over_and_unused_amounts_are_given_back() {
        let limiter = Limiter::new(Duration::from_millis(50));
        assert!(limiter.take(Some(10), "shop", "1.2.3.4", 10).is_ok());
        assert!(limiter.take(Some(10), "shop", "1.2.3.4", 1).is_err());
        std::thread::sleep(Duration::from_millis(60));
        assert!(limiter.take(Some(10), "shop", "1.2.3.4", 10).is_ok());

        let limiter = Limiter::new(DAY);
        assert!(limiter.take(Some(10), "shop", "2001:db8::1", 8).is_ok());
        assert!(limiter.take(Some(10), "shop", "2001:db8::1", 8).is_err());
        limiter.give_back("shop", "2001:db8::1", 8);
        assert!(limiter.take(Some(10), "shop", "2001:db8::1", 8).is_ok());
    }

    #[test]
    fn the_64s_of_one_48_share_a_wider_limit() {
        let limiter = Limiter::new(MINUTE);
        let from = |subnet: u32| format!("2001:db8:1:{subnet:x}::1");
        let passed = (0..100)
            .filter(|&subnet| limiter.take(Some(2), "shop", &from(subnet), 1).is_ok())
            .count();
        assert_eq!(passed, 8);
        assert!(limiter.take(Some(2), "shop", "2001:db8:2::1", 1).is_ok(), "another /48");
    }

    #[test]
    fn a_flood_of_addresses_neither_grows_the_limiter_nor_clears_a_heavy_sender() {
        let limiter = Limiter::new(DAY);
        assert!(limiter.take(Some(10), "shop", "203.0.113.4", 10).is_ok());
        for n in 0..TRACKED + 500 {
            let address = format!("10.{}.{}.{}", n >> 16, (n >> 8) & 255, n & 255);
            assert!(limiter.take(Some(10), "shop", &address, 1).is_ok());
        }
        assert_eq!(limiter.counts().len(), TRACKED);
        assert!(limiter.take(Some(10), "shop", "203.0.113.4", 1).is_err());
    }

    #[test]
    fn storage_budgets_default_and_can_be_set_per_project() {
        let policy = Policy::parse(None).unwrap();
        assert_eq!(policy.storage_budget_bytes, super::DEFAULT_STORAGE_BUDGET_BYTES);
        assert_eq!(policy.project_budget("any"), super::DEFAULT_PROJECT_BUDGET_BYTES);
        assert_eq!(policy.daily_bytes_per_address, 100 * 1024 * 1024);
        let policy = Policy::parse(Some(
            r#"{"projects":{"big":{"storage_budget_bytes":9},"plain":{}},"project_budget_bytes":5}"#,
        ))
        .unwrap();
        assert_eq!(policy.storage_budget_bytes, super::DEFAULT_STORAGE_BUDGET_BYTES);
        assert_eq!((policy.project_budget("big"), policy.project_budget("plain")), (9, 5));
    }

    #[test]
    fn ipv6_addresses_share_a_bucket_per_64() {
        assert_eq!(rate_key("2001:db8:1:2:aaaa::1"), "2001:db8:1:2::/64");
        assert_eq!(rate_key("2001:db8:1:2:ffff:ffff:ffff:ffff"), "2001:db8:1:2::/64");
        assert_ne!(rate_key("2001:db8:1:3::1"), rate_key("2001:db8:1:2::1"));
        assert_eq!(rate_key("::ffff:203.0.113.4"), "203.0.113.4");
        assert_eq!((rate_key("203.0.113.4"), rate_key("-")), ("203.0.113.4".into(), "-".into()));
    }

    #[test]
    fn an_unknown_policy_field_is_an_error() {
        assert!(Policy::parse(Some(r#"{"rate":1}"#)).is_err());
    }
}
