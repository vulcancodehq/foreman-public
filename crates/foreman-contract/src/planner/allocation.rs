use std::collections::BTreeMap;

use crate::config::{ForemanConfig, ResourceAllocate, SerialResource};
use crate::glob::matches_glob;
use crate::snapshot::Snapshot;

use super::{LaneFootprint, needed_resources};

/// Returns the highest leading ASCII number in the basenames of matching paths, or zero.
pub fn resource_maximum(paths: &[String], globs: &[String]) -> u64 {
    paths
        .iter()
        .filter_map(|path| {
            let basename = path.rsplit('/').next().unwrap_or(path);
            let suffix = basename.trim_start_matches(|c: char| c.is_ascii_digit());
            let number = basename[..basename.len() - suffix.len()].parse().ok()?;
            globs
                .iter()
                .any(|glob| matches_glob(path, glob))
                .then_some(number)
        })
        .max()
        .unwrap_or_default()
}

pub fn needs_sequential_allocation(lane: &LaneFootprint, config: &ForemanConfig) -> bool {
    sequential_resources(lane, config).next().is_some()
}

/// Allocates from the base tree, open PRs for other issues, and earlier reservations in the batch.
pub fn allocate_sequential_resources(
    lane: &LaneFootprint,
    config: &ForemanConfig,
    (snapshot, issue): (&Snapshot, u64),
    tree_paths: &[String],
    reserved: &BTreeMap<String, u64>,
) -> BTreeMap<String, u64> {
    let other_pulls = snapshot
        .pull_requests
        .iter()
        .filter(|pr| !pr.closing_issues.contains(&issue));
    sequential_resources(lane, config)
        .map(|resource| {
            let pr_max = other_pulls
                .clone()
                .map(|pr| resource_maximum(&pr.files, &resource.paths))
                .max()
                .unwrap_or_default();
            let number = resource_maximum(tree_paths, &resource.paths)
                .max(pr_max)
                .max(reserved.get(&resource.name).copied().unwrap_or_default())
                .saturating_add(1);
            (resource.name.clone(), number)
        })
        .collect()
}

fn sequential_resources<'a>(
    lane: &LaneFootprint,
    config: &'a ForemanConfig,
) -> impl Iterator<Item = &'a SerialResource> {
    let needed = needed_resources(lane, config);
    config.serial_resources.iter().filter(move |resource| {
        resource.allocate == ResourceAllocate::Sequential && needed.contains(&resource.name)
    })
}
