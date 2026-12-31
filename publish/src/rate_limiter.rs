//! Rate limiter module for the publish crate.
//!
//! This module provides rate limiting functionality for merge proposals.

use janitor_types::publish::MergeProposalStatus;
use std::collections::HashMap;

/// Status of a rate limit check.
#[derive(Debug)]
pub enum RateLimitStatus {
    /// The operation is allowed.
    Allowed,
    /// The operation is rate limited.
    RateLimited,
    /// The operation is rate limited due to bucket limits.
    BucketRateLimited {
        /// The bucket that is rate limited.
        bucket: String,
        /// The current number of open merge proposals.
        open_mps: usize,
        /// The maximum number of open merge proposals allowed.
        max_open_mps: usize,
    },
}

impl RateLimitStatus {
    /// Check if the operation is allowed.
    ///
    /// # Returns
    /// `true` if the operation is allowed, `false` otherwise
    pub fn is_allowed(&self) -> bool {
        matches!(self, RateLimitStatus::Allowed)
    }
}

impl std::fmt::Display for RateLimitStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            RateLimitStatus::Allowed => write!(f, "Allowed"),
            RateLimitStatus::RateLimited => write!(f, "RateLimited"),
            RateLimitStatus::BucketRateLimited {
                bucket,
                open_mps,
                max_open_mps,
            } => write!(
                f,
                "BucketRateLimited: bucket={}, open_mps={}, max_open_mps={}",
                bucket, open_mps, max_open_mps
            ),
        }
    }
}

/// Statistics about rate limiting.
pub struct RateLimitStats {
    /// Number of merge proposals per bucket.
    pub per_bucket: HashMap<String, usize>,
}

/// Trait for rate limiters.
pub trait RateLimiter: Send + Sync {
    /// Set the number of merge proposals per bucket.
    ///
    /// # Arguments
    /// * `mps_per_bucket` - Map of merge proposal status to map of bucket to count
    fn set_mps_per_bucket(
        &mut self,
        mps_per_bucket: &HashMap<MergeProposalStatus, HashMap<String, usize>>,
    );

    /// Check if an operation is allowed for a bucket.
    ///
    /// # Arguments
    /// * `bucket` - The bucket to check
    ///
    /// # Returns
    /// The rate limit status
    fn check_allowed(&self, bucket: &str) -> RateLimitStatus;

    /// Increment the count for a bucket.
    ///
    /// # Arguments
    /// * `bucket` - The bucket to increment
    fn inc(&mut self, bucket: &str);

    /// Get rate limit statistics.
    ///
    /// # Returns
    /// Rate limit statistics, if available
    fn get_stats(&self) -> Option<RateLimitStats>;

    /// Get the maximum number of open merge proposals for a bucket.
    ///
    /// # Arguments
    /// * `bucket` - The bucket to check
    ///
    /// # Returns
    /// The maximum number of open merge proposals, if available
    fn get_max_open(&self, _bucket: &str) -> Option<usize> {
        None
    }
}

/// Rate limiter that always allows operations.
pub struct NonRateLimiter;

impl RateLimiter for NonRateLimiter {
    fn set_mps_per_bucket(
        &mut self,
        _mps_per_bucket: &HashMap<MergeProposalStatus, HashMap<String, usize>>,
    ) {
    }

    fn check_allowed(&self, _bucket: &str) -> RateLimitStatus {
        RateLimitStatus::Allowed
    }

    fn inc(&mut self, _bucket: &str) {}

    fn get_stats(&self) -> Option<RateLimitStats> {
        None
    }
}

/// Rate limiter with a fixed maximum number of merge proposals per bucket.
pub struct FixedRateLimiter {
    /// Maximum number of merge proposals per bucket.
    max_mps_per_bucket: usize,
    /// Current number of open merge proposals per bucket.
    open_mps_per_bucket: Option<HashMap<String, usize>>,
}

impl FixedRateLimiter {
    /// Create a new FixedRateLimiter.
    ///
    /// # Arguments
    /// * `max_mps_per_bucket` - Maximum number of merge proposals per bucket
    ///
    /// # Returns
    /// A new FixedRateLimiter instance
    pub fn new(max_mps_per_bucket: usize) -> Self {
        FixedRateLimiter {
            max_mps_per_bucket,
            open_mps_per_bucket: None,
        }
    }
}

impl RateLimiter for FixedRateLimiter {
    fn set_mps_per_bucket(
        &mut self,
        mps_per_bucket: &HashMap<MergeProposalStatus, HashMap<String, usize>>,
    ) {
        self.open_mps_per_bucket = Some(
            mps_per_bucket
                .get(&MergeProposalStatus::Open)
                .cloned()
                .unwrap_or_default(),
        );
    }

    fn check_allowed(&self, bucket: &str) -> RateLimitStatus {
        if let Some(open_mps_per_bucket) = &self.open_mps_per_bucket {
            if let Some(current) = open_mps_per_bucket.get(bucket) {
                if *current >= self.max_mps_per_bucket {
                    return RateLimitStatus::BucketRateLimited {
                        bucket: bucket.to_string(),
                        open_mps: *current,
                        max_open_mps: self.max_mps_per_bucket,
                    };
                }
            }
        } else {
            // Be conservative
            return RateLimitStatus::RateLimited;
        }
        RateLimitStatus::Allowed
    }

    fn inc(&mut self, bucket: &str) {
        inc_open(&mut self.open_mps_per_bucket, bucket);
    }

    fn get_stats(&self) -> Option<RateLimitStats> {
        open_stats(&self.open_mps_per_bucket)
    }

    fn get_max_open(&self, _bucket: &str) -> Option<usize> {
        Some(self.max_mps_per_bucket)
    }
}

/// Count a newly opened merge proposal, once the open counts are known.
fn inc_open(open_mps_per_bucket: &mut Option<HashMap<String, usize>>, bucket: &str) {
    if let Some(open_mps_per_bucket) = open_mps_per_bucket.as_mut() {
        *open_mps_per_bucket.entry(bucket.to_string()).or_insert(0) += 1;
    }
}

fn open_stats(open_mps_per_bucket: &Option<HashMap<String, usize>>) -> Option<RateLimitStats> {
    open_mps_per_bucket
        .as_ref()
        .map(|per_bucket| RateLimitStats {
            per_bucket: per_bucket.clone(),
        })
}

/// Rate limiter that gradually increases the limit based on absorbed merge proposals.
pub struct SlowStartRateLimiter {
    /// Optional maximum number of merge proposals per bucket.
    max_mps_per_bucket: Option<usize>,
    /// Current number of open merge proposals per bucket.
    open_mps_per_bucket: Option<HashMap<String, usize>>,
    /// Number of absorbed (merged or applied) merge proposals per bucket.
    absorbed_mps_per_bucket: Option<HashMap<String, usize>>,
}

impl SlowStartRateLimiter {
    /// Create a new SlowStartRateLimiter.
    ///
    /// # Arguments
    /// * `max_mps_per_bucket` - Optional maximum number of merge proposals per bucket
    ///
    /// # Returns
    /// A new SlowStartRateLimiter instance
    pub fn new(max_mps_per_bucket: Option<usize>) -> Self {
        SlowStartRateLimiter {
            max_mps_per_bucket,
            open_mps_per_bucket: None,
            absorbed_mps_per_bucket: None,
        }
    }

    /// Get the limit for a bucket based on the number of absorbed merge proposals.
    ///
    /// # Arguments
    /// * `bucket` - The bucket to get the limit for
    ///
    /// # Returns
    /// The limit for the bucket, if available
    fn get_limit(&self, bucket: &str) -> Option<usize> {
        self.absorbed_mps_per_bucket
            .as_ref()
            .map(|absorbed| absorbed.get(bucket).copied().unwrap_or(0) + 1)
    }
}

impl RateLimiter for SlowStartRateLimiter {
    fn check_allowed(&self, bucket: &str) -> RateLimitStatus {
        let (Some(open_mps_per_bucket), Some(limit)) =
            (&self.open_mps_per_bucket, self.get_limit(bucket))
        else {
            // Be conservative
            return RateLimitStatus::RateLimited;
        };
        let current = open_mps_per_bucket.get(bucket).copied().unwrap_or(0);
        // A maximum of 0 means no maximum, as in the Python version.
        let max = self.max_mps_per_bucket.filter(|max| *max > 0);
        for max_open_mps in [max, Some(limit)].into_iter().flatten() {
            if current >= max_open_mps {
                return RateLimitStatus::BucketRateLimited {
                    bucket: bucket.to_string(),
                    open_mps: current,
                    max_open_mps,
                };
            }
        }
        RateLimitStatus::Allowed
    }

    fn get_max_open(&self, bucket: &str) -> Option<usize> {
        let limit = self.get_limit(bucket)?;
        // A maximum of 0 means no maximum, as in `check_allowed`.
        let max = self.max_mps_per_bucket.filter(|max| *max > 0);
        Some(max.map_or(limit, |max| max.min(limit)))
    }

    fn inc(&mut self, bucket: &str) {
        inc_open(&mut self.open_mps_per_bucket, bucket);
    }

    fn set_mps_per_bucket(
        &mut self,
        mps_per_bucket: &HashMap<MergeProposalStatus, HashMap<String, usize>>,
    ) {
        self.open_mps_per_bucket = Some(
            mps_per_bucket
                .get(&MergeProposalStatus::Open)
                .cloned()
                .unwrap_or_default(),
        );
        let mut absorbed_mps_per_bucket = HashMap::new();
        for status in [MergeProposalStatus::Merged, MergeProposalStatus::Applied] {
            for (bucket, count) in mps_per_bucket.get(&status).unwrap_or(&HashMap::new()) {
                absorbed_mps_per_bucket
                    .entry(bucket.to_string())
                    .and_modify(|e| *e += count)
                    .or_insert(*count);
            }
        }
        self.absorbed_mps_per_bucket = Some(absorbed_mps_per_bucket);
    }

    fn get_stats(&self) -> Option<RateLimitStats> {
        open_stats(&self.open_mps_per_bucket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A limiter with a maximum of `max` that has seen `open` open proposals in `bucket`.
    fn scanned(max: usize, open: usize) -> FixedRateLimiter {
        let mut limiter = FixedRateLimiter::new(max);
        let mut mps = HashMap::new();
        mps.insert(
            MergeProposalStatus::Open,
            HashMap::from([("bucket".to_string(), open)]),
        );
        limiter.set_mps_per_bucket(&mps);
        limiter
    }

    #[test]
    fn allowed_below_the_maximum() {
        assert!(scanned(3, 2).check_allowed("bucket").is_allowed());
        assert!(scanned(3, 2).check_allowed("other").is_allowed());
    }

    #[test]
    fn limited_at_the_maximum() {
        match scanned(3, 3).check_allowed("bucket") {
            RateLimitStatus::BucketRateLimited {
                bucket,
                open_mps,
                max_open_mps,
            } => {
                assert_eq!(bucket, "bucket");
                assert_eq!(open_mps, 3);
                assert_eq!(max_open_mps, 3);
            }
            other => panic!("expected the bucket to be limited, got {other:?}"),
        }
    }

    #[test]
    fn limited_after_reaching_the_maximum() {
        let mut limiter = scanned(3, 2);
        assert!(limiter.check_allowed("bucket").is_allowed());
        limiter.inc("bucket");
        assert!(!limiter.check_allowed("bucket").is_allowed());
    }

    #[test]
    fn allowed_after_a_scan_with_no_open_proposals() {
        let mut limiter = FixedRateLimiter::new(3);
        limiter.set_mps_per_bucket(&HashMap::new());
        assert!(limiter.check_allowed("bucket").is_allowed());
    }

    #[test]
    fn limited_before_the_first_scan() {
        let limiter = FixedRateLimiter::new(3);
        assert!(!limiter.check_allowed("bucket").is_allowed());
    }

    const BUCKET: &str = "lintian-fixes";

    fn limiter(
        max: Option<usize>,
        open: usize,
        merged: usize,
        applied: usize,
    ) -> SlowStartRateLimiter {
        let mut limiter = SlowStartRateLimiter::new(max);
        let mut counts = maplit::hashmap! {
            MergeProposalStatus::Open => maplit::hashmap! {},
            MergeProposalStatus::Merged => maplit::hashmap! {},
            MergeProposalStatus::Applied => maplit::hashmap! {},
        };
        for (status, count) in [
            (MergeProposalStatus::Open, open),
            (MergeProposalStatus::Merged, merged),
            (MergeProposalStatus::Applied, applied),
        ] {
            if count > 0 {
                counts
                    .get_mut(&status)
                    .unwrap()
                    .insert(BUCKET.to_string(), count);
            }
        }
        limiter.set_mps_per_bucket(&counts);
        limiter
    }

    /// The limit a bucket was refused at, or `None` when it was allowed.
    fn refused_at(limiter: &SlowStartRateLimiter) -> Option<usize> {
        match limiter.check_allowed(BUCKET) {
            RateLimitStatus::Allowed => None,
            RateLimitStatus::BucketRateLimited {
                bucket,
                open_mps: _,
                max_open_mps,
            } => {
                assert_eq!(bucket, BUCKET);
                Some(max_open_mps)
            }
            RateLimitStatus::RateLimited => panic!("counts are set, expected a bucket decision"),
        }
    }

    #[test]
    fn refuses_everything_before_the_first_refresh() {
        for max in [None, Some(5)] {
            let status = SlowStartRateLimiter::new(max).check_allowed(BUCKET);
            assert!(matches!(status, RateLimitStatus::RateLimited), "{status}");
        }
    }

    #[test]
    fn bucket_with_nothing_absorbed_gets_one_open_proposal() {
        assert_eq!(refused_at(&limiter(Some(10), 0, 0, 0)), None);
        assert_eq!(refused_at(&limiter(Some(10), 1, 0, 0)), Some(1));
        assert_eq!(refused_at(&limiter(Some(10), 2, 0, 0)), Some(1));
    }

    #[test]
    fn limit_is_merged_plus_applied_plus_one() {
        assert_eq!(refused_at(&limiter(Some(10), 3, 2, 1)), None);
        assert_eq!(refused_at(&limiter(Some(10), 4, 2, 1)), Some(4));
        assert_eq!(refused_at(&limiter(Some(10), 5, 2, 1)), Some(4));
    }

    #[test]
    fn overall_maximum_refuses_at_the_boundary() {
        assert_eq!(refused_at(&limiter(Some(3), 2, 10, 0)), None);
        assert_eq!(refused_at(&limiter(Some(3), 3, 10, 0)), Some(3));
        assert_eq!(refused_at(&limiter(Some(3), 4, 10, 0)), Some(3));
    }

    #[test]
    fn slow_start_works_without_an_overall_maximum() {
        assert_eq!(refused_at(&limiter(None, 0, 0, 0)), None);
        assert_eq!(refused_at(&limiter(None, 2, 2, 0)), None);
        assert_eq!(refused_at(&limiter(None, 3, 2, 0)), Some(3));
    }

    #[test]
    fn overall_maximum_of_zero_means_no_maximum() {
        assert_eq!(refused_at(&limiter(Some(0), 1, 2, 0)), None);
        assert_eq!(refused_at(&limiter(Some(0), 3, 2, 0)), Some(3));
    }

    #[test]
    fn inc_counts_towards_the_limit() {
        let mut limiter = limiter(Some(10), 1, 1, 0);
        assert_eq!(refused_at(&limiter), None);
        limiter.inc(BUCKET);
        assert_eq!(refused_at(&limiter), Some(2));
    }

    #[test]
    fn counts_without_an_open_entry_mean_nothing_open() {
        let mut limiter = SlowStartRateLimiter::new(Some(10));
        limiter.set_mps_per_bucket(&maplit::hashmap! {
            MergeProposalStatus::Merged => maplit::hashmap! { BUCKET.to_string() => 2 },
        });
        assert_eq!(refused_at(&limiter), None);
    }

    #[test]
    fn get_stats_is_none_before_a_refresh() {
        assert!(SlowStartRateLimiter::new(Some(5)).get_stats().is_none());
    }

    #[test]
    fn get_stats_reports_open_counts_with_nothing_absorbed() {
        let stats = limiter(Some(5), 3, 0, 0).get_stats().unwrap();
        assert_eq!(stats.per_bucket.get(BUCKET), Some(&3));
    }

    #[test]
    fn get_stats_reports_open_counts_without_an_overall_maximum() {
        let stats = limiter(None, 2, 4, 0).get_stats().unwrap();
        assert_eq!(stats.per_bucket.get(BUCKET), Some(&2));
    }

    #[test]
    fn get_stats_reports_the_same_open_counts_as_the_fixed_limiter() {
        let counts = maplit::hashmap! {
            MergeProposalStatus::Open => maplit::hashmap! { BUCKET.to_string() => 7 },
            MergeProposalStatus::Merged => maplit::hashmap! { BUCKET.to_string() => 1 },
        };
        let mut slow = SlowStartRateLimiter::new(Some(10));
        slow.set_mps_per_bucket(&counts);
        let mut fixed = FixedRateLimiter::new(10);
        fixed.set_mps_per_bucket(&counts);
        assert_eq!(
            slow.get_stats().unwrap().per_bucket,
            fixed.get_stats().unwrap().per_bucket
        );
        assert_eq!(slow.get_stats().unwrap().per_bucket.get(BUCKET), Some(&7));
    }

    #[test]
    fn max_open_is_unknown_before_the_first_refresh() {
        assert_eq!(
            SlowStartRateLimiter::new(Some(10)).get_max_open(BUCKET),
            None
        );
    }

    #[test]
    fn max_open_grows_with_merged_proposals() {
        assert_eq!(limiter(None, 1, 0, 0).get_max_open(BUCKET), Some(1));
        assert_eq!(limiter(None, 1, 4, 0).get_max_open(BUCKET), Some(5));
        assert_eq!(limiter(None, 1, 4, 0).get_max_open("other"), Some(1));
    }

    #[test]
    fn max_open_is_capped_by_the_maximum() {
        assert_eq!(limiter(Some(3), 1, 4, 0).get_max_open(BUCKET), Some(3));
        assert_eq!(limiter(Some(10), 1, 4, 0).get_max_open(BUCKET), Some(5));
        assert_eq!(limiter(Some(0), 1, 4, 0).get_max_open(BUCKET), Some(5));
    }

    #[test]
    fn max_open_matches_refusal_when_the_maximum_binds() {
        let mut limiter = limiter(Some(3), 1, 4, 0);
        limiter.inc(BUCKET);
        limiter.inc(BUCKET);
        assert_eq!(refused_at(&limiter), limiter.get_max_open(BUCKET));
    }
}
