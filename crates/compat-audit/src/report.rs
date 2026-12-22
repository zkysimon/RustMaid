use std::collections::{BTreeMap, BTreeSet};

use anyhow::{ensure, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    baseline::{References, Rows},
    worker::{Reading, Run},
};

#[derive(Default, Serialize)]
struct Counts {
    total: usize,
    resolved: usize,
    matched: usize,
    changed: usize,
    missing: usize,
    lookup_errors: usize,
    inspection_errors: usize,
}

fn same_keys<A, B>(expected: &BTreeMap<String, A>, observed: &BTreeMap<String, B>) -> Result<()> {
    ensure!(
        expected.keys().eq(observed.keys()),
        "invalid evidence coverage: absent rows {:?}, extra rows {:?}",
        expected
            .keys()
            .filter(|k| !observed.contains_key(*k))
            .take(5)
            .collect::<Vec<_>>(),
        observed
            .keys()
            .filter(|k| !expected.contains_key(*k))
            .take(5)
            .collect::<Vec<_>>()
    );
    Ok(())
}

fn compare_group(
    group: &str,
    expected: &Rows,
    observed: &BTreeMap<String, Reading>,
) -> Result<(Counts, Value)> {
    same_keys(expected, observed)?;
    let mut counts = Counts {
        total: expected.len(),
        ..Default::default()
    };
    let mut matched = Vec::new();
    let mut differences = BTreeMap::new();
    let mut origins = BTreeMap::new();
    for (key, before) in expected {
        let change = match &observed[key] {
            Reading::Resolved { value } => {
                counts.resolved += 1;
                // In the surface reference, null records successful module import.
                // The original did not record __name__ in those rows.
                let equal = if group.ends_with("_modules") {
                    let name = value.as_str().context("missing observed module name")?;
                    origins.insert(key, name);
                    true
                } else {
                    value == before
                };
                if equal {
                    counts.matched += 1;
                    matched.push(key);
                    continue;
                }
                counts.changed += 1;
                let mut detail = json!({"status":"changed", "expected":before, "observed":value});
                if let (Some(old), Some(new)) = (before.as_object(), value.as_object()) {
                    let fields: BTreeSet<_> = old
                        .keys()
                        .chain(new.keys())
                        .filter(|field| old.get(*field) != new.get(*field))
                        .collect();
                    detail["changed_fields"] = json!(fields);
                }
                detail
            }
            Reading::Missing { error } => {
                counts.missing += 1;
                json!({"status":"missing", "expected":before, "error":error})
            }
            Reading::LookupError { error } => {
                counts.lookup_errors += 1;
                json!({"status":"lookup_error", "expected":before, "error":error})
            }
            Reading::InspectionError { error } => {
                counts.resolved += 1;
                counts.inspection_errors += 1;
                json!({"status":"inspection_error", "expected":before, "error":error})
            }
        };
        differences.insert(key, change);
    }
    let mut report = json!({"counts":counts, "matched_targets":matched, "differences":differences});
    if group.ends_with("_modules") {
        report["observed_module_names"] = json!(origins);
    }
    Ok((counts, report))
}

pub fn compare(references: &References, run: Run) -> Result<(Value, bool)> {
    same_keys(references, &run.dialects).context("probe dialects")?;
    let mut matched = true;
    let mut dialects = BTreeMap::new();
    for (dialect, reference) in references {
        let observed = &run.dialects[dialect];
        same_keys(&reference.groups, &observed.groups)
            .with_context(|| format!("{dialect} groups"))?;
        let mut groups = BTreeMap::new();
        for (group, expected) in &reference.groups {
            let (n, result) = compare_group(group, expected, &observed.groups[group])
                .with_context(|| format!("{dialect} {group}"))?;
            eprintln!("{dialect} {group}: {}/{} resolved, {}/{} matched, {} changed, {} missing, {} lookup errors, {} inspection errors",
                n.resolved, n.total, n.matched, n.total, n.changed, n.missing, n.lookup_errors, n.inspection_errors);
            matched &= n.matched == n.total;
            groups.insert(group, result);
        }
        dialects.insert(
            dialect,
            json!({
                "reference":reference.metadata,
                "candidate":{"sdk_version":observed.sdk_version, "sdk_file":observed.sdk_file},
                "groups":groups
            }),
        );
    }
    let result = json!({
        "status": if matched { "match" } else { "mismatch" },
        "comparison": "Exact recorded metadata, including async kind, argument kinds and defaults. A shape difference is not a behavioral verdict.",
        "runtime":run.runtime, "dialects":dialects
    });
    Ok((result, matched))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_paths_with_changed_or_uninspectable_shapes_do_not_pass() {
        let shape = json!({"execution":"async", "signature":{"parameters":[]}});
        let expected = Rows::from([
            ("changed".into(), shape.clone()),
            ("opaque".into(), shape.clone()),
            ("absent".into(), shape),
        ]);
        let observed = BTreeMap::from([
            (
                "changed".into(),
                Reading::Resolved {
                    value: json!({"execution":"sync"}),
                },
            ),
            (
                "opaque".into(),
                Reading::InspectionError {
                    error: "no signature".into(),
                },
            ),
            (
                "absent".into(),
                Reading::Missing {
                    error: "missing import".into(),
                },
            ),
        ]);
        let (n, detail) = compare_group("sdk_symbols", &expected, &observed).unwrap();
        assert_eq!(
            (
                n.total,
                n.resolved,
                n.matched,
                n.changed,
                n.missing,
                n.inspection_errors
            ),
            (3, 2, 0, 1, 1, 1)
        );
        assert_eq!(
            detail["differences"]["changed"]["expected"]["execution"],
            "async"
        );
    }

    #[test]
    fn missing_evidence_is_an_audit_error() {
        let expected = Rows::from([("symbol".into(), json!(true))]);
        assert!(compare_group("catalog", &expected, &BTreeMap::new()).is_err());
    }

    #[test]
    fn pinned_plans_include_both_complete_surface_groups() {
        let references = crate::baseline::load().unwrap();
        assert_eq!(references["pyro"].groups["catalog"].len(), 156);
        assert_eq!(references["modify"].groups["sdk_symbols"].len(), 232);
        assert!(references["modify"].groups["declared_symbols"]
            .contains_key("pagermaid.modules.account:bio"));
    }
}
