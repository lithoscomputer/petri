//! A failed write to the run's store ends the lifetime: nothing after it is
//! recorded, no firing fails for it, and the next lifetime resumes from what
//! the store holds. The lease records are the case that matters most: the
//! lease layer once turned a failed lease write into an acquire failure, so
//! a store glitch failed the workflow.

use std::future::ready;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use engine::Event;
use execution::{
    CoordinatorError, CoordinatorEvent, ExecutionId, InvocationId, LeaseState, ResourceLedger,
    ResourceStore, SandboxAllocationKey, SandboxLeaseId, host, read_coordinator_log,
    read_execution_log,
};
use executor::WorkspaceId;
use executor_sandbox::LeaseLedger as _;
use ir::{GraphBuilder, RunStatus, RuntimeSpec, ScopeId};
use runtime::{RunOptions, Runtime};
use store::{
    Access, Digest, LogId, MemoryRunStore, OwnerId, Record, RunKey, RunLogs, RunStore, StoreError,
};
use testkit::{RunDir, add_script};
use tokio::sync::{Mutex as AsyncMutex, Notify};

/// The in-memory store, failing one append to `log`: the one at `fail_at`,
/// counting from 0. A lost reply stores the record, then fails.
struct FailingStore {
    inner:      Arc<MemoryRunStore>,
    log:        LogId,
    fail_at:    usize,
    lost_reply: bool,
    appended:   Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl RunStore for FailingStore {
    async fn open(&self, key: &RunKey, access: Access) -> Result<Arc<dyn RunLogs>, StoreError> {
        Ok(Arc::new(FailingLogs {
            inner:      self.inner.open(key, access).await?,
            log:        self.log,
            fail_at:    self.fail_at,
            lost_reply: self.lost_reply,
            appended:   Arc::clone(&self.appended),
        }))
    }
}

struct FailingLogs {
    inner:      Arc<dyn RunLogs>,
    log:        LogId,
    fail_at:    usize,
    lost_reply: bool,
    appended:   Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl RunLogs for FailingLogs {
    fn locator(&self) -> String {
        self.inner.locator()
    }

    async fn append(&self, log: &LogId, records: &[Record]) -> Result<(), StoreError> {
        let fails =
            *log == self.log && self.appended.fetch_add(1, Ordering::SeqCst) == self.fail_at;
        if fails && !self.lost_reply {
            return Err(StoreError::backend(
                self.locator(),
                "append",
                "the disk is full",
            ));
        }
        self.inner.append(log, records).await?;
        if fails {
            return Err(StoreError::backend(
                self.locator(),
                "append",
                "the reply was lost",
            ));
        }
        Ok(())
    }

    async fn read(&self, log: &LogId) -> Result<Vec<Record>, StoreError> {
        self.inner.read(log).await
    }

    async fn put_blob(&self, bytes: &[u8]) -> Result<Digest, StoreError> {
        self.inner.put_blob(bytes).await
    }

    async fn get_blob(&self, digest: Digest) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get_blob(digest).await
    }
}

fn one_step() -> ir::Graph {
    let mut b = GraphBuilder::new();
    add_script(&mut b, "work", ScopeId::new(0), "echo one");
    b.build()
}

/// A write to `log` fails at its `fail_at`th append: the lifetime ends with
/// the store's failure, nothing fails for it, and a resume finishes the run.
async fn a_failed_write_ends_the_lifetime(log: LogId, fail_at: usize, lost_reply: bool) {
    let key = RunKey::new("failed-write");
    let dir = RunDir::new("store-failure-write");
    let memory = Arc::new(MemoryRunStore::new());
    let store = Arc::new(FailingStore {
        inner: Arc::clone(&memory),
        log,
        fail_at,
        lost_reply,
        appended: Arc::new(AtomicUsize::new(0)),
    });
    let mut options = RunOptions::new(dir.path());
    options.run_key = Some(key.clone());
    let rt = Runtime::standard().store(store).options(options);

    let first = host::run(&rt, one_step()).await;
    let failure = Mutex::new(None);
    match first {
        Err(host::HostError::Coordinator(CoordinatorError::StoreFailed(message))) => {
            *failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(message);
        }
        other => panic!(
            "the lifetime ends with the store's failure, got {:?}",
            other.map(|report| report.status)
        ),
    }

    // Nothing failed for the store: no scope failure, no failed step, no
    // invocation result.
    let logs = memory.open(&key, Access::Read).await.expect("reads");
    let records = read_coordinator_log(&*logs).await.expect("decodes");
    assert!(
        !records
            .iter()
            .any(|record| matches!(record.body, CoordinatorEvent::InvocationFinished { .. })),
        "the run did not end"
    );
    let engine = read_execution_log(&*logs, ExecutionId::new(0))
        .await
        .expect("the engine log reads");
    assert!(
        !engine.log.events().any(|event| match event {
            Event::ScopeFailed { .. } => true,
            Event::StepFinished { outcome, .. } => outcome.status.failure_info().is_some(),
            _ => false,
        }),
        "no firing failed for the store: {:?}",
        failure.lock().unwrap_or_else(PoisonError::into_inner)
    );

    // The next lifetime resumes from what the store holds and succeeds.
    let report = host::resume(&rt).await;
    assert!(
        matches!(&report, Ok(report) if report.status == RunStatus::Success),
        "the resumed run succeeds: {:?}",
        report.map(|report| report.status)
    );
}

/// The lease's reservation, the first resource record.
#[tokio::test]
async fn a_lease_write_that_fails_ends_the_lifetime_and_the_run_resumes() {
    a_failed_write_ends_the_lifetime(LogId::Resources, 0, false).await;
}

#[tokio::test]
async fn a_lease_write_whose_reply_is_lost_ends_the_lifetime_and_the_run_resumes() {
    a_failed_write_ends_the_lifetime(LogId::Resources, 0, true).await;
}

/// The coordinator's own append after the run's creation (`run.started`,
/// the graph, the root's declarations): the lifetime ends with the store's
/// failure too, not the record's.
#[tokio::test]
async fn a_coordinator_write_that_fails_ends_the_lifetime_and_the_run_resumes() {
    a_failed_write_ends_the_lifetime(LogId::Coordinator, 4, false).await;
}

/// Logs whose resource appends, once armed, land and then stall until the
/// test resumes them: the caller can be dropped after its record is stored.
struct StallingLogs {
    inner:  Arc<dyn RunLogs>,
    armed:  AtomicBool,
    landed: Notify,
    resume: Notify,
}

#[async_trait::async_trait]
impl RunLogs for StallingLogs {
    fn locator(&self) -> String {
        self.inner.locator()
    }

    async fn append(&self, log: &LogId, records: &[Record]) -> Result<(), StoreError> {
        self.inner.append(log, records).await?;
        if *log == LogId::Resources && self.armed.swap(false, Ordering::SeqCst) {
            self.landed.notify_one();
            self.resume.notified().await;
        }
        Ok(())
    }

    async fn read(&self, log: &LogId) -> Result<Vec<Record>, StoreError> {
        self.inner.read(log).await
    }

    async fn put_blob(&self, bytes: &[u8]) -> Result<Digest, StoreError> {
        self.inner.put_blob(bytes).await
    }

    async fn get_blob(&self, digest: Digest) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get_blob(digest).await
    }
}

/// A run with one reserved lease, and the ledger over its stalling logs.
async fn a_reserved_lease() -> (Arc<StallingLogs>, ResourceLedger, SandboxLeaseId) {
    let memory = MemoryRunStore::new();
    let key = RunKey::new("aborted-write");
    let inner = memory
        .open(&key, Access::Create {
            owner: OwnerId::mint(),
        })
        .await
        .expect("the run is created");
    let stalling = Arc::new(StallingLogs {
        inner,
        armed: AtomicBool::new(false),
        landed: Notify::new(),
        resume: Notify::new(),
    });
    let logs: Arc<dyn RunLogs> = stalling.clone();
    let mut resources = ResourceStore::load(&logs).await.expect("resource store");
    let scope = ScopeId::new(0);
    let lease = resources
        .ensure_record(
            SandboxAllocationKey {
                invocation: InvocationId::ROOT,
                scope:      engine::ScopeIdentity::Declared(scope),
            },
            "host",
            WorkspaceId::scoped(None, scope),
            RuntimeSpec::default(),
            None,
        )
        .await
        .expect("reservation")
        .lease;
    let ledger = ResourceLedger::new(Arc::new(AsyncMutex::new(resources)));
    (stalling, ledger, lease)
}

/// A release aborts a scope's acquire, which can be inside a lease write
/// whose record has already landed. The write still finishes, so the
/// release's own record takes the next seq instead of colliding with it.
#[tokio::test]
async fn a_lease_write_whose_caller_is_aborted_still_completes() {
    let (stalling, ledger, lease) = a_reserved_lease().await;

    stalling.armed.store(true, Ordering::SeqCst);
    let acquire = tokio::spawn({
        let ledger = ledger.clone();
        async move { ledger.allocating(lease, "host", "fingerprint").await }
    });
    stalling.landed.notified().await;
    acquire.abort();
    assert!(acquire.await.expect_err("aborted").is_cancelled());
    stalling.resume.notify_one();

    ledger
        .stopped(lease)
        .await
        .expect("the release's write lands");
    let record = ResourceStore::load(&(stalling as Arc<dyn RunLogs>))
        .await
        .expect("the log reads")
        .resolve(lease)
        .expect("the lease is recorded")
        .clone();
    assert_eq!(record.state, LeaseState::Stopped);
    assert_eq!(record.fingerprint.as_deref(), Some("fingerprint"));
}

/// An aborted lease write never lands behind the release's back: the next
/// reader of the ledger, which decides what there is to clean up, sees it.
#[tokio::test]
async fn an_aborted_lease_write_lands_before_the_next_read() {
    let (_logs, ledger, lease) = a_reserved_lease().await;
    // Polled once, then dropped, before any task it spawned has run.
    tokio::select! {
        biased;
        _ = ledger.allocating(lease, "host", "fingerprint") => panic!("the write was still pending"),
        () = ready(()) => {}
    }
    let record = ledger
        .lookup(lease)
        .await
        .expect("the ledger reads")
        .expect("the lease is recorded");
    assert_eq!(record.fingerprint.as_deref(), Some("fingerprint"));
}
