//! Azure compute quota checks using the provider's family and regional usage rows.
use super::cloud_quotas::record;
use crate::{
    quotas::{
        evaluate_capacity, ComputeCapacity, QuotaDemand, QuotaIdentity, QuotaObservation,
        QuotaOutcome, QuotaResult,
    },
    CheckResult,
};
use alien_azure_clients::{
    azure::models::compute_rp::Usage, ComputeUsagesApi, ResourceSku, ResourceSkusApi,
};
use alien_core::{
    compute_planner::MachineRoom,
    instance_catalog::{find_instance_type, InstanceTypeSpec},
    AzureClientConfig, CapacityGroup, ComputeCluster, ComputeClusterOutputs, Platform,
    ResourceStatus, Stack, StackResourceState, StackState,
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};

fn identity(subscription: &str, region: &str, metric: &str) -> QuotaIdentity {
    QuotaIdentity {
        platform: Platform::Azure,
        service: "Microsoft.Compute".into(),
        provider_id: metric.into(),
        name: if metric.starts_with("sku/") {
            "VM SKU availability"
        } else {
            "Compute vCPUs"
        }
        .into(),
        scope: format!("{subscription}/{region}"),
        increase_url:
            "https://portal.azure.com/#view/Microsoft_Azure_Capacity/QuotaMenuBlade/~/overview"
                .into(),
    }
}

/// Match the provider family exactly; missing or duplicate usage rows are unknown.
pub fn observation(usages: &[Usage], metric: &str) -> Option<QuotaObservation> {
    let mut rows = usages
        .iter()
        .filter(|row| row.name.value.as_deref() == Some(metric));
    let row = rows.next()?;
    if rows.next().is_some() {
        return None;
    }
    Some(QuotaObservation {
        used: f64::from(row.current_value),
        limit: row.limit as f64,
    })
}

fn sku<'a>(skus: &'a [ResourceSku], machine: &str) -> Option<&'a ResourceSku> {
    let mut rows = skus.iter().filter(|sku| {
        sku.resource_type
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("virtualMachines"))
            && sku
                .name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(machine))
    });
    let row = rows.next()?;
    if rows.next().is_some() {
        return None;
    }
    Some(row)
}

fn demands(
    stack: &Stack,
    state: &StackState,
    skus: &[ResourceSku],
) -> Option<BTreeMap<String, QuotaDemand>> {
    demands_for(stack, state, skus, false)
}

fn demands_for(
    stack: &Stack,
    state: &StackState,
    skus: &[ResourceSku],
    required: bool,
) -> Option<BTreeMap<String, QuotaDemand>> {
    let mut demands = BTreeMap::<String, QuotaDemand>::new();
    let mut total = QuotaDemand {
        peak: 0.0,
        held: 0.0,
    };
    let mut surges = BTreeMap::new();
    let mut total_surge = 0.0;
    for (id, entry) in &stack.resources {
        let Some(cluster) = entry.config.downcast_ref::<ComputeCluster>() else {
            continue;
        };
        let current = state.resources.get(id).filter(|current| {
            current.status != ResourceStatus::Deleted
                && !(current.status == ResourceStatus::Pending
                    && current.internal_state.is_none()
                    && current.last_failed_state.is_none())
        });
        let old = current.and_then(|current| current.config.downcast_ref::<ComputeCluster>());
        for group in &cluster.capacity_groups {
            let previous = old.and_then(|old| {
                old.capacity_groups
                    .iter()
                    .find(|old| old.group_id == group.group_id)
            });
            if current.is_some_and(|current| current.status == ResourceStatus::Running)
                && previous.is_some_and(|old| {
                    old.instance_type == group.instance_type
                        && !old.disks_differ(group)
                        && old.min_size == group.min_size
                        && old.max_size == group.max_size
                })
            {
                continue;
            }
            let machine = group.instance_type.as_deref()?;
            let code = sku(skus, machine)?
                .family
                .as_deref()
                .filter(|family| !family.is_empty())?
                .to_string();
            let per_machine = f64::from(find_instance_type(Platform::Azure, machine)?.vcpu);
            let held = match current {
                None => None,
                Some(current) if current.status != ResourceStatus::Running => return None,
                Some(current) => {
                    let outputs = current
                        .outputs
                        .as_ref()?
                        .downcast_ref::<ComputeClusterOutputs>()?;
                    let held = outputs
                        .capacity_group_statuses
                        .iter()
                        .find(|held| held.group_id == group.group_id);
                    if previous.is_some() && held.is_none() {
                        return None;
                    }
                    held
                }
            };
            let old_units = match held {
                Some(held) => Some((
                    sku(skus, &held.instance_type)?.family.clone()?,
                    f64::from(find_instance_type(Platform::Azure, &held.instance_type)?.vcpu),
                )),
                None => None,
            };
            let current_count = held.map_or(0, |held| held.current_machines);
            let shares_quota = old_units
                .as_ref()
                .is_some_and(|(old_code, _)| *old_code == code);
            let plan = ComputeCapacity {
                min: group.min_size,
                max: group.max_size,
                current: current_count,
                units: per_machine,
                previous_units: old_units.as_ref().map_or(0.0, |(_, units)| *units),
                replaces: previous.is_some_and(|old| {
                    old.instance_type != group.instance_type || old.disks_differ(group)
                }),
                shares_quota,
            };
            let demand = demands.entry(code.clone()).or_insert(QuotaDemand {
                peak: 0.0,
                held: 0.0,
            });
            plan.add_to(demand, surges.entry(code.clone()).or_insert(0.0), required);
            if shares_quota {
                demand.held += f64::from(current_count) * plan.previous_units;
            }
            ComputeCapacity {
                shares_quota: true,
                ..plan
            }
            .add_to(&mut total, &mut total_surge, required);
            total.held += f64::from(current_count) * plan.previous_units;
        }
    }
    if !demands.is_empty() {
        demands.insert("cores".into(), total);
    }
    Some(demands)
}

/// Whether the subscription cannot use the SKU anywhere in the region. Zone restrictions are
/// separate: a SKU restricted in every zone can still run without one.
fn location_restricted(sku: &ResourceSku, region: &str) -> bool {
    sku.restrictions.iter().any(|restriction| {
        if !restriction
            .restriction_type
            .eq_ignore_ascii_case("Location")
        {
            return false;
        }
        let locations = restriction
            .restriction_info
            .as_ref()
            .map(|info| &info.locations)
            .filter(|locations| !locations.is_empty())
            .unwrap_or(&restriction.values);
        locations.is_empty()
            || locations
                .iter()
                .any(|location| location.eq_ignore_ascii_case(region))
    })
}

/// Restriction checks must not infer a location ban from a single unavailable zone.
fn availability(sku: &ResourceSku, region: &str, selected: &[String]) -> QuotaOutcome {
    let available = sku.available_zones_in(region);
    let offered = sku
        .location_info
        .iter()
        .filter(|info| info.location.eq_ignore_ascii_case(region))
        .flat_map(|info| &info.zones)
        .collect::<Vec<_>>();
    let location_restricted = location_restricted(sku, region);
    if location_restricted
        || (!offered.is_empty() && available.is_empty())
        || (!offered.is_empty() && selected.iter().any(|zone| !available.contains(zone)))
    {
        QuotaOutcome::Fail {
            used: 0.0,
            limit: 0.0,
            needed: 1.0,
        }
    } else if offered.is_empty() {
        QuotaOutcome::Unknown {
            reason: "SKU zone availability was not returned for the target location".into(),
        }
    } else {
        QuotaOutcome::Pass {
            used: 0.0,
            limit: 1.0,
            needed: 1.0,
        }
    }
}

/// The compute SKUs and quota rows of one region, read once for automatic machine selection.
/// Selection and the quota check below read the same rows through [`observation`].
pub struct ComputeRoom {
    region: String,
    skus: Vec<ResourceSku>,
    usages: Vec<Usage>,
}

impl ComputeRoom {
    /// The reason as text when either read fails: selection then stays on the plain catalog
    /// pick, and the caller says why it could not use quota.
    pub async fn read(
        skus: &dyn ResourceSkusApi,
        usages: &dyn ComputeUsagesApi,
        region: &str,
    ) -> Result<Self, String> {
        Ok(Self {
            region: region.to_string(),
            skus: skus
                .list_resource_skus(region)
                .await
                .map_err(|err| format!("reading the VM SKUs failed: {err}"))?,
            usages: usages
                .list_compute_usages(region)
                .await
                .map_err(|err| format!("reading the compute usages failed: {err}"))?,
        })
    }

    /// Free vCPUs of the machine's quota family and of the region, or `None` when a row is
    /// missing or the subscription cannot use the SKU in the region (zone restrictions don't count).
    pub fn free_quota(&self, machine: &str) -> Option<FreeQuota> {
        let sku = sku(&self.skus, machine)?;
        if location_restricted(sku, &self.region) {
            return None;
        }
        let family = sku.family.as_deref().filter(|family| !family.is_empty())?;
        let free = |metric: &str| observation(&self.usages, metric).map(|row| row.limit - row.used);
        Some(FreeQuota {
            family: family.to_string(),
            family_free: free(family)?,
            regional_free: free("cores")?,
        })
    }

    /// The smaller of the family's and the region's free vCPUs.
    pub fn free_cores(&self, machine: &str) -> Option<f64> {
        let free = self.free_quota(machine)?;
        Some(free.family_free.min(free.regional_free))
    }

    /// Whether `machines` of the machine fit the family and regional quota.
    pub fn has_room(&self, spec: &InstanceTypeSpec, machines: u32) -> bool {
        self.free_cores(spec.machine_type)
            .is_some_and(|free| free >= f64::from(spec.vcpu) * f64::from(machines))
    }
}

#[cfg(test)]
impl ComputeRoom {
    /// eastus2 as the first real proof saw it: Dsv5 limit 0, Dsv6 limit 10 with 6 regional
    /// vCPUs in use.
    pub(crate) fn eastus2_fixture() -> Self {
        let mut skus: Vec<ResourceSku> =
            serde_json::from_str(include_str!("fixtures/azure-compute-skus.json")).unwrap();
        for row in &mut skus {
            row.restrictions.clear();
        }
        skus.extend(
            serde_json::from_str::<Vec<ResourceSku>>(include_str!(
                "fixtures/azure-compute-skus-v6.json"
            ))
            .unwrap(),
        );
        let mut usages: Vec<Usage> =
            serde_json::from_str(include_str!("fixtures/azure-compute-usages.json")).unwrap();
        usages.retain(|row| row.name.value.as_deref() != Some("cores"));
        usages.extend(
            serde_json::from_str::<Vec<Usage>>(include_str!(
                "fixtures/azure-compute-usages-v6.json"
            ))
            .unwrap(),
        );
        Self {
            region: "eastus".into(),
            skus,
            usages,
        }
    }
}

/// Free vCPUs of one machine's quota family and of the region.
pub struct FreeQuota {
    pub family: String,
    pub family_free: f64,
    pub regional_free: f64,
}

/// Quota that automatic selection hands out pool by pool. Each pool's choice is held against
/// the free quota before the next pool chooses, so two new pools that each fit alone are not
/// both put on a series that has room for one. A pool that is installed keeps its machine
/// series and holds nothing: its machines are already in the usage rows.
pub struct PoolQuotaLedger<'a> {
    room: &'a ComputeRoom,
    installed_series: BTreeMap<String, &'static str>,
    held: RefCell<BTreeMap<String, (String, f64)>>,
    checked: RefCell<BTreeMap<String, Vec<(&'static str, u32)>>>,
    placed: RefCell<BTreeSet<String>>,
}

impl<'a> PoolQuotaLedger<'a> {
    pub fn new(room: &'a ComputeRoom, state: &StackState) -> Self {
        let installed_series = state
            .resources
            .values()
            .filter_map(|resource| {
                Some((resource, resource.config.downcast_ref::<ComputeCluster>()?))
            })
            .flat_map(|(resource, cluster)| {
                cluster.capacity_groups.iter().filter(move |group| {
                    crate::mutations::compute_cluster::group_was_created(resource, &group.group_id)
                })
            })
            .filter_map(|group| {
                let spec = find_instance_type(Platform::Azure, group.instance_type.as_deref()?)?;
                Some((group.group_id.clone(), spec.series))
            })
            .collect();
        Self {
            room,
            installed_series,
            held: RefCell::default(),
            checked: RefCell::default(),
            placed: RefCell::default(),
        }
    }

    /// Pools that asked for room and found none in any series, with the series and machine
    /// counts they asked about, in the order asked.
    pub fn without_room(&self) -> Vec<(String, Vec<(&'static str, u32)>)> {
        let placed = self.placed.borrow();
        self.checked
            .borrow()
            .iter()
            .filter(|(pool, _)| !placed.contains(*pool))
            .map(|(pool, asked)| (pool.clone(), asked.clone()))
            .collect()
    }
}

impl MachineRoom for PoolQuotaLedger<'_> {
    fn has_room(&self, pool_id: &str, spec: &InstanceTypeSpec, machines: u32) -> bool {
        if let Some(series) = self.installed_series.get(pool_id) {
            return spec.series == *series;
        }
        let need = f64::from(spec.vcpu) * f64::from(machines);
        let fits = self.room.free_quota(spec.machine_type).is_some_and(|free| {
            let held = self.held.borrow();
            let others = held.iter().filter(|(pool, _)| pool.as_str() != pool_id);
            let family_held: f64 = others
                .clone()
                .filter(|(_, (family, _))| *family == free.family)
                .map(|(_, (_, cores))| cores)
                .sum();
            let regional_held: f64 = others.map(|(_, (_, cores))| cores).sum();
            free.family_free - family_held >= need && free.regional_free - regional_held >= need
        });
        let mut checked = self.checked.borrow_mut();
        let asked = checked.entry(pool_id.to_string()).or_default();
        if !asked.contains(&(spec.series, machines)) {
            asked.push((spec.series, machines));
        }
        // A pool asks again when it needs a bigger machine, and the last answer is the one it
        // launches with.
        let mut placed = self.placed.borrow_mut();
        if fits {
            placed.insert(pool_id.to_string());
        } else {
            placed.remove(pool_id);
        }
        fits
    }

    fn commit(&self, pool_id: &str, spec: &InstanceTypeSpec, machines: u32) {
        if self.installed_series.contains_key(pool_id) {
            return;
        }
        let family = sku(&self.room.skus, spec.machine_type)
            .and_then(|sku| sku.family.clone())
            .unwrap_or_default();
        self.held.borrow_mut().insert(
            pool_id.to_string(),
            (family, f64::from(spec.vcpu) * f64::from(machines)),
        );
    }
}

/// Missing observations or an unfinished operation cannot establish a certain
/// launch. Image-driven replacements may also be resolved after this check.
fn launches_now(group: &CapacityGroup, current: Option<&StackResourceState>) -> Option<bool> {
    let Some(current) = current else {
        return Some(group.min_size > 0);
    };
    if current.status != ResourceStatus::Running {
        return None;
    }
    let old = current.config.downcast_ref::<ComputeCluster>()?;
    if !old
        .capacity_groups
        .iter()
        .any(|old| old.group_id == group.group_id)
    {
        return Some(group.min_size > 0);
    }
    let held = current
        .outputs
        .as_ref()?
        .downcast_ref::<ComputeClusterOutputs>()?
        .capacity_group_statuses
        .iter()
        .find(|held| held.group_id == group.group_id)?;
    Some(
        group.min_size > held.current_machines
            || (held.current_machines > 0
                && group.max_size > 0
                && group.instance_type.as_deref()? != held.instance_type),
    )
}

pub async fn check(
    stack: &Stack,
    state: &StackState,
    config: &AzureClientConfig,
    skus: &dyn ResourceSkusApi,
    usages: &dyn ComputeUsagesApi,
    result: &mut CheckResult,
) {
    if !stack
        .resources
        .values()
        .any(|entry| entry.config.downcast_ref::<ComputeCluster>().is_some())
    {
        return;
    }
    let region = config.region.as_deref().unwrap_or("eastus");
    let skus = skus.list_resource_skus(region).await.ok();
    let unknown = || QuotaOutcome::Unknown {
        reason: "compute SKU, quota read, or held capacity is unresolved".into(),
    };
    for (id, entry) in &stack.resources {
        let Some(cluster) = entry.config.downcast_ref::<ComputeCluster>() else {
            continue;
        };
        let current = state.resources.get(id).filter(|current| {
            current.status != ResourceStatus::Deleted
                && !(current.status == ResourceStatus::Pending
                    && current.internal_state.is_none()
                    && current.last_failed_state.is_none())
        });
        let old = current.and_then(|current| current.config.downcast_ref::<ComputeCluster>());
        for group in &cluster.capacity_groups {
            if group.max_size == 0 {
                continue;
            }
            if current.is_some_and(|current| current.status == ResourceStatus::Running)
                && old.is_some_and(|old| {
                    old.capacity_groups.iter().any(|previous| {
                        previous.group_id == group.group_id
                            && previous.instance_type == group.instance_type
                            && !previous.disks_differ(group)
                            && previous.min_size == group.min_size
                            && previous.max_size == group.max_size
                            && old.selected_failure_domains.get(&group.group_id)
                                == cluster.selected_failure_domains.get(&group.group_id)
                    })
                })
            {
                continue;
            }
            let machine = group.instance_type.as_deref();
            let selected = cluster
                .selected_failure_domains
                .get(&group.group_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let outcome = machine
                .and_then(|machine| sku(skus.as_deref()?, machine))
                .map(|sku| availability(sku, region, selected))
                .unwrap_or_else(unknown);
            let outcome = if outcome.blocks() && launches_now(group, current) != Some(true) {
                QuotaOutcome::Warn {
                    message: "VM SKU is unavailable in the selected location or zones. No immediate machine launch is confirmed; deployment can proceed, but subsequent scaling or replacement may fail.".into(),
                }
            } else {
                outcome
            };
            record(
                result,
                QuotaResult {
                    quota: identity(
                        &config.subscription_id,
                        region,
                        &format!("sku/{}", machine.unwrap_or("unresolved")),
                    ),
                    outcome,
                },
            );
        }
    }
    let Some(demands) = skus.as_ref().and_then(|skus| demands(stack, state, skus)) else {
        record(
            result,
            QuotaResult {
                quota: identity(&config.subscription_id, region, "cores"),
                outcome: unknown(),
            },
        );
        return;
    };
    if demands.is_empty() {
        return;
    }
    let usages = usages.list_compute_usages(region).await.ok();
    let required = demands_for(
        stack,
        state,
        skus.as_ref().expect("resolved SKU inputs"),
        true,
    )
    .expect("same resolved capacity inputs");
    for (metric, demand) in demands {
        record(
            result,
            QuotaResult {
                quota: identity(&config.subscription_id, region, &metric),
                outcome: evaluate_capacity(
                    required[&metric],
                    demand,
                    usages
                        .as_ref()
                        .and_then(|usages| observation(usages, &metric)),
                ),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quotas::evaluate;
    use alien_azure_clients::{
        azure::{AzureClientConfigExt, ServiceOverrides},
        AzureComputeUsagesClient, AzureResourceSkusClient, AzureTokenCache,
    };
    use alien_core::{CapacityGroup, ResourceLifecycle, ResourceOutputs, StackResourceState};
    use httpmock::{Method::GET, MockServer};
    use serde_json::json;
    use std::collections::HashMap;

    #[tokio::test]
    async fn a_failed_usage_read_is_reported_with_its_reason() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(GET)
                    .path_contains("/providers/Microsoft.Compute/skus");
                then.status(200).json_body(json!({"value": []}));
            })
            .await;
        server
            .mock_async(|when, then| {
                when.method(GET).path_contains("/locations/eastus2/usages");
                then.status(200)
                    .json_body(json!({"value": "usage-shape-marker"}));
            })
            .await;
        let config = AzureClientConfig::mock().with_service_overrides(ServiceOverrides {
            endpoints: HashMap::from([("management".into(), server.base_url())]),
        });
        let skus = AzureResourceSkusClient::new(
            reqwest::Client::new(),
            AzureTokenCache::new(config.clone()),
        );
        let usages =
            AzureComputeUsagesClient::new(reqwest::Client::new(), AzureTokenCache::new(config));
        let reason = match ComputeRoom::read(&skus, &usages, "eastus2").await {
            Ok(_) => panic!("the usage read fails"),
            Err(reason) => reason,
        };
        assert!(
            reason.starts_with("reading the compute usages failed"),
            "{reason}"
        );
        assert!(
            reason.contains("usage-shape-marker"),
            "the reason keeps the underlying failure: {reason}"
        );
    }

    fn skus() -> Vec<ResourceSku> {
        serde_json::from_str(include_str!("fixtures/azure-compute-skus.json")).unwrap()
    }
    fn stack(machine: &str, max: u32) -> Stack {
        stack_with_min(machine, 0, max)
    }

    fn stack_with_min(machine: &str, min: u32, max: u32) -> Stack {
        Stack::new("quota-test".into())
            .add(
                ComputeCluster::new("cluster".into())
                    .capacity_group(CapacityGroup {
                        group_id: "pool".into(),
                        instance_type: Some(machine.into()),
                        min_size: min,
                        max_size: max,
                        profile: None,
                        scale_policy: None,
                        nested_virtualization: None,
                        data_disk_gib_range: None,
                    })
                    .build(),
                ResourceLifecycle::Live,
            )
            .build()
    }

    #[tokio::test]
    async fn denied_and_incomplete_reads_warn_without_hiding_sku_failures() {
        // Exercise the complete checker and real paginated readers. A first-page
        // zero-core row must never be used when the following page is denied.
        for (deny_skus, later_page, restricted) in [
            (true, false, false),
            (false, false, false),
            (false, true, false),
            (false, true, true),
        ] {
            let server = MockServer::start_async().await;
            let mut rows = skus();
            if !restricted {
                for row in &mut rows {
                    row.restrictions.clear();
                }
            }
            let sku_read = server
                .mock_async(|when, then| {
                    when.method(GET)
                        .path_contains("/providers/Microsoft.Compute/skus");
                    if deny_skus {
                        then.status(403);
                    } else {
                        then.status(200).json_body(json!({"value": rows}));
                    }
                })
                .await;
            let usage_read = server.mock_async(|when, then| {
                when.method(GET).path_contains("/locations/eastus/usages");
                if later_page {
                    then.status(200).json_body(json!({
                        "value": [{"name":{"value":"cores"},"currentValue":0,"limit":0,"unit":"Count"}],
                        "nextLink": format!("{}/usage-page-2", server.base_url())
                    }));
                } else {
                    then.status(403);
                }
            }).await;
            let next_page = server
                .mock_async(|when, then| {
                    when.method(GET).path("/usage-page-2");
                    then.status(403);
                })
                .await;
            let config = AzureClientConfig::mock().with_service_overrides(ServiceOverrides {
                endpoints: HashMap::from([("management".into(), server.base_url())]),
            });
            let sku_client = AzureResourceSkusClient::new(
                reqwest::Client::new(),
                AzureTokenCache::new(config.clone()),
            );
            let usage_client = AzureComputeUsagesClient::new(
                reqwest::Client::new(),
                AzureTokenCache::new(config.clone()),
            );
            let mut result = CheckResult::success();
            check(
                &stack_with_min("Standard_D2s_v5", 1, 1),
                &StackState::new(Platform::Azure),
                &config,
                &sku_client,
                &usage_client,
                &mut result,
            )
            .await;

            assert!(sku_read.hits_async().await > 0);
            assert_eq!(usage_read.hits_async().await > 0, !deny_skus);
            assert_eq!(next_page.hits_async().await > 0, later_page);
            assert_eq!(result.success, !restricted);
            assert!(!result.warnings.is_empty());
            assert!(result.quota_results.iter().any(|row| {
                row.quota.provider_id == "cores"
                    && matches!(row.outcome, QuotaOutcome::Unknown { .. })
            }));
            assert_eq!(
                result
                    .quota_results
                    .iter()
                    .filter(|row| row.outcome.blocks())
                    .count(),
                usize::from(restricted),
            );
            if restricted {
                assert!(result.quota_results.iter().any(|row| {
                    row.quota.provider_id == "sku/Standard_D2s_v5" && row.outcome.blocks()
                }));
            } else {
                assert!(matches!(result.status, Some(crate::CheckStatus::Unknown)));
            }
        }
    }

    #[tokio::test]
    async fn restricted_sku_blocks_only_confirmed_immediate_launches() {
        let server = MockServer::start_async().await;
        let sku_read = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path_contains("/providers/Microsoft.Compute/skus");
                then.status(200).json_body(json!({"value": skus()}));
            })
            .await;
        let usage_read = server
            .mock_async(|when, then| {
                when.method(GET).path_contains("/locations/eastus/usages");
                then.status(200).json_body(json!({"value": [
                {"name":{"value":"cores"},"currentValue":2,"limit":100,"unit":"Count"},
                {"name":{"value":"standardDSv5Family"},"currentValue":2,"limit":100,"unit":"Count"}
            ]}));
            })
            .await;
        let config = AzureClientConfig::mock().with_service_overrides(ServiceOverrides {
            endpoints: HashMap::from([("management".into(), server.base_url())]),
        });
        let sku_client = AzureResourceSkusClient::new(
            reqwest::Client::new(),
            AzureTokenCache::new(config.clone()),
        );
        let usage_client = AzureComputeUsagesClient::new(
            reqwest::Client::new(),
            AzureTokenCache::new(config.clone()),
        );
        // (old machine, observed count, desired min, desired max, should block).
        // The old pool has min=0/max=1. Usage permits every scenario; only
        // entitlement can reject the operation.
        for (old_machine, held, min, max, blocks) in [
            (None, Some(0), 0, 1, false),
            (None, Some(0), 1, 1, true),
            (Some("Standard_D2s_v5"), Some(1), 0, 2, false),
            (Some("Standard_D2s_v5"), Some(0), 1, 1, true),
            (Some("Standard_F2s_v2"), Some(1), 0, 1, true),
            (Some("Standard_F2s_v2"), Some(0), 0, 1, false),
            (Some("Standard_F2s_v2"), None, 0, 1, false),
        ] {
            let mut state = StackState::new(Platform::Azure);
            if let Some(machine) = old_machine {
                let old = stack(machine, 1);
                let mut current = StackResourceState::new_pending(
                    "cluster".into(),
                    old.resources["cluster"].config.clone(),
                    None,
                    vec![],
                );
                current.status = ResourceStatus::Running;
                if let Some(count) = held {
                    current.outputs = Some(ResourceOutputs::new(serde_json::from_value::<ComputeClusterOutputs>(json!({
                        "clusterId":"quota-test","horizonReady":true,"totalMachines":count,
                        "capacityGroupStatuses":[{"groupId":"pool","instanceType":machine,"currentMachines":count,"desiredMachines":count}]
                    })).unwrap()));
                }
                state.resources.insert("cluster".into(), current);
            }
            let mut result = CheckResult::success();
            check(
                &stack_with_min("Standard_D2s_v5", min, max),
                &state,
                &config,
                &sku_client,
                &usage_client,
                &mut result,
            )
            .await;
            let sku = result
                .quota_results
                .iter()
                .find(|row| row.quota.provider_id == "sku/Standard_D2s_v5")
                .expect("a changed launch plan must check SKU entitlement");
            assert_eq!(
                sku.outcome.blocks(),
                blocks,
                "old={old_machine:?}, held={held:?}, min={min}, max={max}: {result:?}"
            );
            assert_eq!(result.success, !blocks);
            assert!(sku
                .quota
                .increase_url
                .starts_with("https://portal.azure.com/"));
            if !blocks {
                assert!(matches!(sku.outcome, QuotaOutcome::Warn { .. }));
                assert!(result
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("sku/Standard_D2s_v5")));
            }
        }
        sku_read.assert_hits_async(7).await;
        usage_read.assert_hits_async(6).await;
    }

    #[test]
    fn real_applied_zero_family_and_regional_usage() {
        let usages: Vec<Usage> =
            serde_json::from_str(include_str!("fixtures/azure-compute-usages.json")).unwrap();
        assert_eq!(
            observation(&usages, "cores"),
            Some(QuotaObservation {
                used: 6.0,
                limit: 10.0
            })
        );
        assert_eq!(
            observation(&usages, "standardDSv5Family"),
            Some(QuotaObservation {
                used: 0.0,
                limit: 0.0
            })
        );
        let demands = demands(
            &stack("Standard_D2s_v5", 1),
            &StackState::new(Platform::Azure),
            &skus(),
        )
        .unwrap();
        assert!(evaluate(
            demands["standardDSv5Family"],
            observation(&usages, "standardDSv5Family")
        )
        .blocks());
        assert!(!evaluate(demands["cores"], observation(&usages, "cores")).blocks());
        assert!(observation(&usages, "missing").is_none());
        let mut duplicate = usages.clone();
        duplicate.extend(usages);
        assert!(observation(&duplicate, "cores").is_none());
    }

    fn room() -> ComputeRoom {
        ComputeRoom::eastus2_fixture()
    }

    #[test]
    fn room_follows_the_family_and_regional_quota_rows() {
        let room = room();
        let spec = |name| find_instance_type(Platform::Azure, name).unwrap();
        assert!(
            !room.has_room(spec("Standard_D2s_v5"), 1),
            "Dsv5 limit is 0"
        );
        assert!(
            room.has_room(spec("Standard_D2s_v6"), 2),
            "4 of 4 free cores"
        );
        assert!(
            !room.has_room(spec("Standard_D2s_v6"), 3),
            "regional cores run out"
        );
        assert!(
            !room.has_room(spec("Standard_D4s_v6"), 2),
            "8 cores need 4 free"
        );
        assert_eq!(room.free_cores("Standard_B1s"), None, "unknown SKU");
        // A SKU restricted in every zone still runs without a zone, as eastus2 does today.
        let mut zoned = self::room();
        for row in &mut zoned.skus {
            row.restrictions = vec![serde_json::from_value(json!({
                "type": "Zone", "values": ["eastus"],
                "restrictionInfo": {"locations": ["eastus"], "zones": ["1", "2", "3"]},
                "reasonCode": "NotAvailableForSubscription"
            }))
            .unwrap()];
        }
        assert!(zoned.has_room(
            find_instance_type(Platform::Azure, "Standard_D2s_v6").unwrap(),
            2
        ));
        for row in &mut zoned.skus {
            row.restrictions = vec![serde_json::from_value(json!({
                "type": "Location", "values": ["eastus"],
                "restrictionInfo": {"locations": ["eastus"]},
                "reasonCode": "NotAvailableForSubscription"
            }))
            .unwrap()];
        }
        assert!(!zoned.has_room(
            find_instance_type(Platform::Azure, "Standard_D2s_v6").unwrap(),
            2
        ));
    }

    /// Reads a real subscription. Run by hand with `AZURE_PROOF_TOKEN`, `AZURE_PROOF_SUBSCRIPTION`
    /// and `AZURE_PROOF_REGION` set: `cargo test -p alien-preflights --lib real_azure -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "reads a real Azure subscription"]
    async fn real_azure_selection_follows_the_regions_quota() {
        use alien_core::{
            instance_catalog::{select_instance_type_with_room, WorkloadRequirements},
            AzureCredentials,
        };
        let env = |name| std::env::var(name).expect(name);
        let region = env("AZURE_PROOF_REGION");
        let config = AzureClientConfig {
            subscription_id: env("AZURE_PROOF_SUBSCRIPTION"),
            tenant_id: "proof".into(),
            region: Some(region.clone()),
            credentials: AzureCredentials::AccessToken {
                token: env("AZURE_PROOF_TOKEN"),
            },
            service_overrides: None,
        };
        let http = reqwest::Client::new();
        let sku_client =
            AzureResourceSkusClient::new(http.clone(), AzureTokenCache::new(config.clone()));
        let usage_client = AzureComputeUsagesClient::new(http, AzureTokenCache::new(config));
        let room = ComputeRoom::read(&sku_client, &usage_client, &region)
            .await
            .expect("the subscription's SKUs and usages are readable");
        let gib = 1024 * 1024 * 1024;
        let requirements = WorkloadRequirements {
            total_cpu_at_desired: 3.0,
            total_memory_bytes_at_desired: 12 * gib,
            total_cpu_at_max: 3.0,
            total_memory_bytes_at_max: 12 * gib,
            max_cpu_per_container: 1.0,
            max_memory_per_container: 4 * gib,
            max_ephemeral_storage_bytes: 10 * gib,
            gpu: None,
            architecture: None,
            nested_virt: true,
        };
        for machine in ["Standard_D2s_v5", "Standard_D2s_v6"] {
            println!("{machine}: free cores {:?}", room.free_cores(machine));
        }
        let plain =
            alien_core::instance_catalog::select_instance_type(Platform::Azure, &requirements)
                .unwrap();
        let picked =
            select_instance_type_with_room(Platform::Azure, &requirements, 2, &|spec, machines| {
                room.has_room(spec, machines)
            })
            .unwrap();
        println!(
            "plain pick {} -> pick with room {}",
            plain.instance_type, picked.instance_type
        );
    }

    #[test]
    fn current_generation_skus_charge_their_provider_family() {
        let skus: Vec<ResourceSku> =
            serde_json::from_str(include_str!("fixtures/azure-compute-skus-v6.json")).unwrap();
        // Rows the Compute Usages API returns for eastus; the family names keep its casing.
        let usages: Vec<Usage> =
            serde_json::from_str(include_str!("fixtures/azure-compute-usages-v6.json")).unwrap();
        for (machine, family) in [
            ("Standard_D2s_v6", "StandardDsv6Family"),
            ("Standard_E2s_v6", "StandardEsv6Family"),
            ("Standard_D2as_v6", "standardDav6Family"),
        ] {
            let demands =
                demands(&stack(machine, 3), &StackState::new(Platform::Azure), &skus).unwrap();
            let expected = QuotaDemand {
                peak: 6.0,
                held: 0.0,
            };
            assert_eq!(demands[family], expected, "{machine}");
            assert_eq!(demands["cores"], expected, "{machine}");
            assert!(observation(&usages, family).is_some(), "{family}");
            crate::quotas::validate_warning_overrides(Platform::Azure, &[family.into()])
                .unwrap_or_else(|_| panic!("{family} quota failures can be overridden"));
        }
    }

    #[test]
    fn location_and_zone_restrictions_are_distinct() {
        let skus = skus();
        let mut sku = sku(&skus, "Standard_D2s_v5").unwrap().clone();
        assert!(availability(&sku, "eastus", &[]).blocks());
        sku.restrictions.retain(|r| r.restriction_type == "Zone");
        sku.restrictions[0].restriction_info.as_mut().unwrap().zones = vec!["1".into()];
        assert!(!availability(&sku, "eastus", &[]).blocks());
        assert!(availability(&sku, "eastus", &["1".into()]).blocks());
        assert!(!availability(&sku, "eastus", &["2".into()]).blocks());
        assert!(matches!(
            availability(&sku, "unlisted", &[]),
            QuotaOutcome::Unknown { .. }
        ));
    }

    #[test]
    fn resize_and_family_switch_credit_only_matching_held_capacity() {
        let old = stack("Standard_D2s_v5", 2);
        let mut state = StackState::new(Platform::Azure);
        let mut current = StackResourceState::new_pending(
            "cluster".into(),
            old.resources["cluster"].config.clone(),
            None,
            vec![],
        );
        current.status = ResourceStatus::Running;
        current.outputs=Some(ResourceOutputs::new(serde_json::from_value::<ComputeClusterOutputs>(json!({
            "clusterId":"quota-test","horizonReady":true,"totalMachines":2,
            "capacityGroupStatuses":[{"groupId":"pool","instanceType":"Standard_D2s_v5","currentMachines":2,"desiredMachines":2}]
        })).unwrap()));
        state.resources.insert("cluster".into(), current);
        let skus = skus();
        assert!(demands(&old, &state, &skus).unwrap().is_empty());
        // Same machine and bounds, a new data disk: machines are replaced one
        // at a time, so the replacement needs quota while the old ones run.
        let mut resized_disks = old.clone();
        let entry = resized_disks.resources.get_mut("cluster").unwrap();
        let mut cluster = entry
            .config
            .downcast_ref::<ComputeCluster>()
            .unwrap()
            .clone();
        cluster.capacity_groups[0].profile = Some(alien_core::MachineProfile {
            cpu: "2".into(),
            memory_bytes: 8 << 30,
            ephemeral_storage_bytes: 20 << 30,
            architecture: None,
            gpu: None,
            data_disk: Some(alien_core::DataDiskRequirement {
                size_bytes: 30 << 30,
            }),
        });
        entry.config = alien_core::Resource::new(cluster);
        let maximum = demands(&resized_disks, &state, &skus).unwrap();
        let immediate = demands_for(&resized_disks, &state, &skus, true).unwrap();
        for metric in ["cores", "standardDSv5Family"] {
            assert_eq!(
                maximum[metric],
                QuotaDemand {
                    peak: 4.0,
                    held: 4.0
                }
            );
            assert_eq!(
                immediate[metric],
                QuotaDemand {
                    peak: 6.0,
                    held: 4.0
                }
            );
        }
        let immediate = demands_for(&stack("Standard_D2s_v5", 3), &state, &skus, true).unwrap();
        for metric in ["cores", "standardDSv5Family"] {
            assert_eq!(
                immediate[metric],
                QuotaDemand {
                    peak: 4.0,
                    held: 4.0
                }
            );
        }
        let resized = demands(&stack("Standard_D2s_v5", 3), &state, &skus).unwrap();
        assert_eq!(
            resized["cores"],
            QuotaDemand {
                peak: 6.0,
                held: 4.0
            }
        );
        assert_eq!(resized["standardDSv5Family"], resized["cores"]);
        let switched = demands(&stack("Standard_F2s_v2", 3), &state, &skus).unwrap();
        assert_eq!(
            switched["cores"],
            QuotaDemand {
                peak: 6.0,
                held: 4.0
            }
        );
        assert_eq!(
            switched["standardFSv2Family"],
            QuotaDemand {
                peak: 6.0,
                held: 0.0
            }
        );
        state.resources.get_mut("cluster").unwrap().status = ResourceStatus::ProvisionFailed;
        assert!(demands(&old, &state, &skus).is_none());
    }

    /// A region with `dsv5` / `dsv6` family vCPUs and `regional` vCPUs free.
    fn room_with(dsv5: u32, dsv6: u32, regional: u32) -> ComputeRoom {
        let mut room = ComputeRoom::eastus2_fixture();
        room.usages = ["standardDSv5Family", "StandardDsv6Family", "cores"]
            .into_iter()
            .zip([dsv5, dsv6, regional])
            .map(|(name, free)| {
                serde_json::from_value(json!({
                    "currentValue": 0, "limit": free,
                    "name": {"value": name, "localizedValue": name}, "unit": "Count"
                }))
                .unwrap()
            })
            .collect();
        room
    }

    fn spec(name: &str) -> &'static alien_core::instance_catalog::InstanceTypeSpec {
        find_instance_type(Platform::Azure, name).unwrap()
    }

    #[test]
    fn pools_do_not_reuse_the_same_free_quota() {
        // Four free cores in each series and eight in the region: two pools of four cores
        // each fit, one per series.
        let room = room_with(4, 4, 8);
        let state = StackState::new(Platform::Azure);
        let ledger = PoolQuotaLedger::new(&room, &state);
        assert!(ledger.has_room("a", spec("Standard_D2s_v5"), 2));
        ledger.commit("a", spec("Standard_D2s_v5"), 2);
        assert!(
            !ledger.has_room("b", spec("Standard_D2s_v5"), 2),
            "Dsv5's four cores belong to pool a"
        );
        assert!(ledger.has_room("b", spec("Standard_D2s_v6"), 2));
        ledger.commit("b", spec("Standard_D2s_v6"), 2);
        // A third pool is out of regional quota in any series.
        assert!(!ledger.has_room("c", spec("Standard_D2s_v6"), 1));
    }

    #[test]
    fn an_explicit_pool_holds_its_quota_before_automatic_ones_choose() {
        let room = room_with(4, 4, 8);
        let state = StackState::new(Platform::Azure);
        let ledger = PoolQuotaLedger::new(&room, &state);
        ledger.commit("explicit", spec("Standard_D2s_v5"), 2);
        assert!(!ledger.has_room("auto", spec("Standard_D2s_v5"), 2));
        assert!(ledger.has_room("auto", spec("Standard_D2s_v6"), 2));
        // Asking again for the same pool replaces its hold instead of adding to it.
        ledger.commit("explicit", spec("Standard_D2s_v5"), 1);
        assert!(ledger.has_room("auto", spec("Standard_D2s_v5"), 1));
    }

    #[test]
    fn each_pool_without_room_reports_its_own_checked_series() {
        let room = room_with(2, 2, 3);
        let state = StackState::new(Platform::Azure);
        let ledger = PoolQuotaLedger::new(&room, &state);
        // Pool a finds room in Dsv6 after Dsv5 had none; pool b finds none anywhere.
        assert!(!ledger.has_room("a", spec("Standard_D2s_v5"), 2));
        assert!(ledger.has_room("a", spec("Standard_D2s_v6"), 1));
        ledger.commit("a", spec("Standard_D2s_v6"), 1);
        assert!(!ledger.has_room("b", spec("Standard_D2s_v5"), 2));
        assert!(!ledger.has_room("b", spec("Standard_D2s_v6"), 2));
        let without = ledger.without_room();
        assert_eq!(
            without,
            vec![("b".to_string(), vec![("Dsv5", 2), ("Dsv6", 2)])]
        );
    }

    /// A pool asks again for a bigger machine when its daemons do not fit on the first one.
    /// Quota for the first machine does not launch the one it ends up with.
    #[test]
    fn a_pool_without_quota_for_the_bigger_machine_it_asks_again_for_is_reported() {
        let room = room_with(0, 4, 4);
        let state = StackState::new(Platform::Azure);
        let ledger = PoolQuotaLedger::new(&room, &state);
        assert!(!ledger.has_room("general", spec("Standard_D2s_v5"), 2));
        assert!(ledger.has_room("general", spec("Standard_D2s_v6"), 2));
        assert!(!ledger.has_room("general", spec("Standard_D4s_v5"), 2));
        assert!(!ledger.has_room("general", spec("Standard_D4s_v6"), 2));
        assert_eq!(
            ledger.without_room(),
            [("general".to_string(), vec![("Dsv5", 2), ("Dsv6", 2)])]
        );
    }

    #[test]
    fn an_installed_pool_keeps_its_series_and_ignores_quota() {
        let room = room_with(0, 0, 0);
        let mut state = StackState::new(Platform::Azure);
        let cluster = ComputeCluster::new("compute".into())
            .capacity_group(CapacityGroup {
                group_id: "general".into(),
                instance_type: Some("Standard_D4s_v6".into()),
                min_size: 1,
                max_size: 2,
                profile: None,
                scale_policy: None,
                nested_virtualization: None,
                data_disk_gib_range: None,
            })
            .build();
        let mut resource = StackResourceState::new_pending(
            "compute-cluster".into(),
            alien_core::Resource::new(cluster),
            Some(alien_core::ResourceLifecycle::Live),
            Vec::new(),
        );
        // An installed deployment: running.
        resource.status = alien_core::ResourceStatus::Running;
        resource.internal_state = Some(json!({"opaque": true}));
        state.resources.insert("compute".into(), resource);
        let ledger = PoolQuotaLedger::new(&room, &state);
        assert!(ledger.has_room("general", spec("Standard_D8s_v6"), 3));
        assert!(!ledger.has_room("general", spec("Standard_D4s_v5"), 1));
        assert!(ledger.without_room().is_empty());
    }
}
