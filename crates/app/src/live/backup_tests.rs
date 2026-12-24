use super::*;
use fs2::FileExt;
use std::{fs, sync::mpsc as blocking, time::Duration};

/// Drive the production supervisor with a synthetic account cycle. A blocking
/// write detached by a cancelled HTTP or dispatch task can finish *after* the
/// cycle future returns. Replacing files before the executor joins it loses data.
#[test]
#[ignore = "uses the paired native snapshot reader in PAGERMAID_TEST_APP"]
fn recovery_joins_old_writers_under_the_lease_before_restarting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let instance = Instance::open(dir.path())?;
    let asset = instance.root.join("data/asset");
    fs::write(&asset, b"approved")?;
    let program =
        std::env::var_os("PAGERMAID_TEST_APP").context("missing native snapshot reader")?;
    let archive = pagermaid_backup::command::create(&instance.root, program.as_ref())?.verify()?;
    fs::write(&asset, b"live")?;
    let lock = instance.root.join("data/.pagermaid-session.lock");
    let lease = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&lock)?;
    FileExt::try_lock_exclusive(&lease)?;
    let notice = Action {
        op: "edit".into(),
        chat_id: 42,
        message_id: Some(19),
        text: "restored".into(),
        extra: serde_json::Value::Null,
    };
    let mut staged = Some(Exit::Restore(
        Restore {
            owner: 42,
            archive,
            notice: notice.clone(),
            failure: "restore failed".into(),
        },
        lease,
    ));
    let mut cycles = 0;
    let joined = Arc::new(std::sync::atomic::AtomicBool::new(false));
    supervise(instance, |instance, result| {
        let first = staged.take();
        let asset = asset.clone();
        let lock = lock.clone();
        let expected = notice.clone();
        let joined = joined.clone();
        cycles += 1;
        async move {
            assert!(Instance::acquire(&instance.root).is_err());
            if let Some(exit) = first {
                assert!(result.is_none());
                let (writer, end_of_cycle) = blocking::channel::<()>();
                tokio::spawn(async move {
                    std::future::pending::<()>().await;
                    drop(writer);
                });
                let (entered, started) = tokio::sync::oneshot::channel();
                tokio::task::spawn_blocking(move || {
                    entered.send(()).unwrap();
                    assert!(matches!(
                        end_of_cycle.recv_timeout(Duration::from_secs(5)),
                        Err(blocking::RecvTimeoutError::Disconnected)
                    ));
                    assert!(FileExt::try_lock_exclusive(&File::open(lock).unwrap()).is_err());
                    fs::write(asset, b"last old write").unwrap();
                    joined.store(true, std::sync::atomic::Ordering::Release);
                });
                started.await?;
                return Ok(exit);
            }
            assert!(joined.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(result, Some((42, expected)));
            assert_eq!(fs::read(asset)?, b"approved");
            FileExt::try_lock_exclusive(&File::open(lock)?)?;
            Ok(Exit::Stop)
        }
    })?;
    assert_eq!(cycles, 2);
    Ok(())
}
