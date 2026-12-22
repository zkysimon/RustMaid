//! Optional declaration-only acceptance. The Rust parent scores the individual
//! worker observations; totals or signatures alone cannot make a site pass.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{baseline, oracle, worker};

const PINS: &str = include_str!("../fixtures/declaration-archives.json");

#[derive(Deserialize, Serialize)]
struct Catalog {
    sdk_version: String,
    reference_methods: BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize)]
struct Signature {
    signature: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Site {
    archive: String,
    path: String,
    line: u32,
    origin: String,
    method: String,
    spelling: String,
    form: String,
    positional: usize,
    keywords: Vec<String>,
    dynamic_args: bool,
    dynamic_kwargs: bool,
    invalid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    builder_keywords: Option<Vec<String>>,
    // One entry for each attempted binding. A null value means Signature.bind succeeded.
    checks: BTreeMap<String, Option<String>>,
}

#[derive(Deserialize)]
struct Dialect {
    sdk: Value,
    verified_archives: Value,
    signatures: BTreeMap<String, Signature>,
    reference_consumed_options: Option<BTreeSet<String>>,
    declarations: Vec<Site>,
}

#[derive(Default, Serialize)]
struct Count {
    total: usize,
    bound: usize,
    changed: usize,
}

impl Count {
    fn record(&mut self, bound: bool) {
        self.total += 1;
        self.bound += usize::from(bound);
        self.changed += usize::from(!bound);
    }
}

fn required_checks<'a>(method: &'a str, dialect: &str) -> BTreeSet<&'a str> {
    let mut names = BTreeSet::from([method]);
    if method == "sub_command" {
        names.insert("listener");
    }
    if dialect == "modify" {
        names.extend(["NewMessage", "MessageEdited"]);
    }
    names
}

fn evaluate(site: &Site, dialect: &str, signatures: &BTreeMap<String, Signature>) -> Result<bool> {
    ensure!(
        site.checks
            .keys()
            .map(String::as_str)
            .eq(required_checks(&site.method, dialect)),
        "missing or unexpected binding evidence"
    );
    let mut bound = true;
    for (name, error) in &site.checks {
        let measured = signatures
            .get(name)
            .with_context(|| format!("missing signature record for {name}"))?;
        ensure!(
            measured.signature.is_some() != measured.error.is_some(),
            "ambiguous signature record for {name}"
        );
        if error.is_none() {
            ensure!(measured.signature.is_some() && !site.dynamic_args && !site.dynamic_kwargs && site.invalid.is_none(),
                "{name} reported a bound site without a measured signature or determinate arguments");
        } else {
            bound = false;
        }
    }
    Ok(bound)
}

fn summarize(
    dialect: &str,
    mut probe: Dialect,
    ready: Vec<Value>,
    pins: &Value,
) -> Result<(Value, bool)> {
    ensure!(
        &probe.verified_archives == pins,
        "incomplete or incorrect {dialect} archive verification receipts"
    );
    let counts = if dialect == "pyro" {
        BTreeMap::from([("listener", 172), ("raw_listener", 1), ("sub_command", 13)])
    } else {
        BTreeMap::from([("listener", 320), ("sub_command", 15)])
    };
    let archives: BTreeSet<_> = pins
        .as_array()
        .context("invalid archive pins")?
        .iter()
        .map(|pin| pin["archive"].as_str().context("missing archive filename"))
        .collect::<Result<_>>()?;
    let parent_ready = ready
        == [
            json!({"dialect":dialect,"kind":"message","command":format!("compat_probe_{dialect}")}),
        ];
    let mut locations = BTreeSet::new();
    let mut scanned = BTreeSet::new();
    let mut by_method = BTreeMap::<String, Count>::new();
    let mut by_check = BTreeMap::<String, Count>::new();
    let mut total = Count::default();
    let mut failures = Vec::new();
    for site in &mut probe.declarations {
        ensure!(
            site.line > 0
                && archives.contains(site.archive.as_str())
                && counts.contains_key(site.method.as_str())
                && locations.insert((&site.archive, &site.path, site.line)),
            "unexpected or duplicate {dialect} site {}:{}",
            site.path,
            site.line
        );
        scanned.insert(site.archive.as_str());
        if let Some(removed) = &probe.reference_consumed_options {
            let forwarded: Vec<_> = site
                .keywords
                .iter()
                .filter(|k| !removed.contains(*k))
                .cloned()
                .collect();
            ensure!(
                dialect == "modify"
                    && removed.contains("__parent_command")
                    && site.builder_keywords.as_ref() == Some(&forwarded),
                "incorrect forwarded keyword evidence for {}:{}",
                site.path,
                site.line
            );
        } else {
            ensure!(
                dialect == "pyro" && site.builder_keywords.is_none(),
                "missing Modify option forwarding evidence"
            );
        }
        if site.method == "sub_command" && !parent_ready {
            site.checks
                .get_mut("sub_command")
                .context("missing sub_command measurement")?
                .get_or_insert_with(|| {
                    "the worker did not advertise the fixture parent registration".into()
                });
        }
        let bound = evaluate(site, dialect, &probe.signatures)
            .with_context(|| format!("{dialect} {}:{} @{}", site.path, site.line, site.spelling))?;
        total.record(bound);
        by_method
            .entry(site.method.clone())
            .or_default()
            .record(bound);
        for (name, error) in &site.checks {
            by_check
                .entry(name.clone())
                .or_default()
                .record(error.is_none());
        }
        if !bound {
            let failed: BTreeMap<_, _> = site
                .checks
                .iter()
                .filter_map(|(name, e)| e.as_ref().map(|s| (name, s)))
                .collect();
            failures.push(json!({"archive":site.archive,"path":site.path,"line":site.line,"method":site.method,"errors":failed}));
        }
    }
    ensure!(
        scanned == archives
            && counts
                .iter()
                .all(|(k, n)| by_method.get(*k).is_some_and(|c| c.total == *n)),
        "incomplete {dialect} archive or method coverage"
    );
    eprintln!(
        "{dialect} archived declarations: {}/{} bound, {} changed",
        total.bound, total.total, total.changed
    );
    for failure in &failures {
        eprintln!(
            "  {}:{} {}: {}",
            failure["path"], failure["line"], failure["method"], failure["errors"]
        );
    }
    let passed = total.changed == 0 && parent_ready;
    let report = json!({
        "total":total.total, "bound":total.bound, "changed":total.changed,
        "methods":by_method, "binding_checks":by_check, "failures":failures,
        "verified_archives":probe.verified_archives, "sdk":probe.sdk, "signatures":probe.signatures,
        "reference_consumed_options":probe.reference_consumed_options,
        "parent_ready":parent_ready, "worker_registrations":ready, "declarations":probe.declarations,
    });
    Ok((report, passed))
}

pub fn audit(exe: &Path, repo: &Path, archives: &Path, timeout: Duration) -> Result<(Value, bool)> {
    let directory = archives
        .canonicalize()
        .with_context(|| format!("locate archive directory {}", archives.display()))?;
    ensure!(
        directory.is_dir(),
        "expected an archive directory: {}",
        directory.display()
    );
    let pins: Value = serde_json::from_str(PINS)?;
    let catalogs: BTreeMap<_, Catalog> = [
        ("pyro", serde_json::from_slice(baseline::PYRO_CATALOG)?),
        ("modify", serde_json::from_slice(baseline::MODIFY_CATALOG)?),
    ]
    .into();
    let mut run: worker::Run<Dialect> = worker::run(
        exe,
        timeout,
        include_str!("../fixtures/declaration_plugin.py"),
        |support| {
            fs::write(
                support.join("_compat_declarations.py"),
                include_str!("../fixtures/declarations.py"),
            )?;
            fs::write(
                support.join("_pinned_decorator_audit.py"),
                oracle::read(repo, oracle::DECORATORS)?,
            )?;
            // The historical Modify listener is inert data for an AST literal lookup.
            fs::write(
                support.join("modify-listener.txt"),
                oracle::read(repo, oracle::MODIFY_LISTENER)?,
            )?;
            let plan = json!({"directory":directory,"archives":pins,"catalogs":catalogs});
            fs::write(
                support.join("declaration-plan.json"),
                serde_json::to_vec(&plan)?,
            )?;
            Ok(())
        },
    )?;
    let mut dialects = BTreeMap::new();
    let mut matched = true;
    for dialect in ["pyro", "modify"] {
        let ready = run.registrations_for(dialect);
        let probe = run
            .dialects
            .remove(dialect)
            .context("missing declaration observations")?;
        ensure!(
            probe.sdk["version"] == catalogs[dialect].sdk_version,
            "unexpected {dialect} SDK version"
        );
        let (report, passed) = summarize(dialect, probe, ready, &pins[dialect])?;
        matched &= passed;
        dialects.insert(dialect, report);
    }
    Ok((
        json!({"status":if matched {"match"} else {"mismatch"},
        "runtime":run.runtime,"dialects":dialects}),
        matched,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subcommand_needs_parent_and_both_modify_builders() {
        let mut site: Site = serde_json::from_value(json!({
            "archive":"fixture.zip","line":1,"path":"test.py","method":"sub_command","origin":"listener(...)(callback).sub_command",
            "form":"factory","spelling":"test.sub_command","positional":0,"keywords":["outgoing"],"builder_keywords":["outgoing"],
            "dynamic_args":false,"dynamic_kwargs":false,"checks":{"sub_command":null,"listener":null,"NewMessage":null}
        })).unwrap();
        let mut signatures: BTreeMap<_, _> = required_checks("sub_command", "modify")
            .into_iter()
            .map(|name| {
                (
                    name.to_owned(),
                    Signature {
                        signature: Some("(**kwargs)".into()),
                        error: None,
                    },
                )
            })
            .collect();
        assert!(evaluate(&site, "modify", &signatures).is_err());
        site.checks.insert(
            "MessageEdited".into(),
            Some("unexpected keyword outgoing".into()),
        );
        assert!(!evaluate(&site, "modify", &signatures).unwrap());
        site.checks.insert("MessageEdited".into(), None);
        assert!(evaluate(&site, "modify", &signatures).unwrap());
        signatures.insert(
            "sub_command".into(),
            Signature {
                signature: None,
                error: Some("missing parent method".into()),
            },
        );
        assert!(evaluate(&site, "modify", &signatures).is_err());
    }
}
