//! Synchronize the alias and Casbin files used by existing SDKs. The transaction
//! that changes a table also marks its file dirty. Publishing a file twice after
//! a crash is harmless. Compare before replacing a concurrently edited file.

use std::{collections::BTreeMap, path::Path};

use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, TransactionBehavior};

use crate::{config::aliases, files, permissions};

const NAMES: [&str; 2] = ["alias.json", "gm_policy.csv"];

fn import(db: &Connection, name: &str, bytes: Option<&[u8]>) -> Result<()> {
    if name == "alias.json" {
        let map = bytes
            .and_then(|data| {
                let bytes = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data);
                serde_json::from_slice::<BTreeMap<String, String>>(bytes).ok()
            })
            .unwrap_or_default();
        // Legacy startup falls back to an empty alias map on malformed JSON;
        // retain the original bytes until the administrator explicitly edits it.
        db.execute("DELETE FROM pm_aliases", [])?;
        for (command, alias) in map {
            db.execute(
                "INSERT INTO pm_aliases VALUES (?1, ?2)",
                params![command, alias],
            )?;
        }
    } else {
        let policy = bytes.unwrap_or(include_bytes!("../../../pagermaid/assets/gm_policy.csv"));
        db.execute("DELETE FROM pm_roles", [])?;
        db.execute("DELETE FROM pm_policy", [])?;
        permissions::import_policy(
            db,
            std::str::from_utf8(policy).context("policy must be UTF-8")?,
        )?;
    }
    Ok(())
}

fn render(db: &Connection, name: &str) -> Result<Vec<u8>> {
    if name == "alias.json" {
        return Ok(serde_json::to_vec(&aliases(db)?)?);
    }
    let mut policy = String::new();
    let mut stmt = db.prepare(
        "SELECT subject, permission, action, effect FROM pm_policy
        ORDER BY subject, permission, action, effect",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let fields: [String; 4] = [r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?];
        policy.push_str(&format!("p, {}\n", fields.join(", ")));
    }
    let mut stmt = db.prepare("SELECT subject, role FROM pm_roles ORDER BY subject, role")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let (subject, role): (String, String) = (r.get(0)?, r.get(1)?);
        policy.push_str(&format!("g, {subject}, {role}\n"));
    }
    Ok(policy.into_bytes())
}

pub(crate) fn initialize(db: &Connection, dir: &Path) -> Result<()> {
    for name in NAMES {
        let bytes = files::read(&dir.join(name))?;
        import(db, name, bytes.as_deref())?;
        db.execute(
            "INSERT INTO pm_mirrors (name, content, dirty) VALUES (?1, ?2, 0)",
            params![name, bytes],
        )?;
    }
    Ok(())
}

fn previous(db: &Connection, name: &str) -> Result<(Option<Vec<u8>>, bool)> {
    Ok(db.query_row(
        "SELECT content, dirty FROM pm_mirrors WHERE name=?1",
        [name],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

#[derive(Default)]
pub(crate) struct Monitor {
    stamps: Option<[Option<files::Stamp>; 2]>,
}

impl Monitor {
    pub(crate) fn reconcile(
        &mut self,
        db: &mut Connection,
        dir: &Path,
        strict: bool,
    ) -> Result<()> {
        let stamps = [
            files::stamp(&dir.join(NAMES[0]))?,
            files::stamp(&dir.join(NAMES[1]))?,
        ];
        if !strict && self.stamps.as_ref() == Some(&stamps) {
            let dirty: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pm_mirrors WHERE dirty=1)",
                [],
                |r| r.get(0),
            )?;
            if !dirty {
                return Ok(());
            }
        }
        // Stat is just a fast path for passive packets. Command reads compare
        // the actual bytes, including in-place file edits with identical timestamps.
        // All decisions that publish or import are rechecked under the write lock.
        let mut changed = false;
        for name in NAMES {
            let (previous, dirty) = previous(db, name)?;
            if dirty || files::read(&dir.join(name))? != previous {
                changed = true;
                break;
            }
        }
        if !changed {
            self.stamps = Some(stamps);
            return Ok(());
        }

        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for name in NAMES {
            let path = dir.join(name);
            let (last, dirty) = previous(&tx, name)?;
            let current = files::read(&path)?;
            let content = if dirty {
                let desired = render(&tx, name)?;
                if current.as_deref() != Some(&desired) {
                    ensure!(current == last, "{} changed concurrently; pending SQLite and external file versions were preserved", path.display());
                    files::publish(&path, &desired)?;
                }
                Some(desired)
            } else if last != current {
                import(&tx, name, current.as_deref())?;
                current
            } else {
                continue;
            };
            tx.execute(
                "UPDATE pm_mirrors SET content=?2, dirty=0 WHERE name=?1",
                params![name, content],
            )?;
        }
        tx.commit()?;
        // Use pre-read stamps. A file changed during this call will be verified on
        // the next read instead of associating stale content with a newer stamp.
        self.stamps = Some(stamps);
        Ok(())
    }
}
