//! Two-way synchronization worker. The Qt window communicates through [`Model`].

use super::capabilities::{self, Capabilities};
use super::changes::{Limits, Poll, Tracker};
use super::model::{self, Model, SyncError};
use super::observe::LocalTree;
use super::pass::{self, Pair};
use super::{Command, Shared, store, watch};
use crate::{
    entities::{
        RemotesColumn, RemotesEntity, RemotesModel, SyncDirsActiveModel, SyncDirsColumn,
        SyncDirsEntity, SyncDirsModel, SyncItemsColumn, SyncItemsEntity,
    },
    login::{self, LoginRequest},
    migrations::{Migrator, MigratorTrait},
    rclone::{self, RcloneListFilter},
    util,
};
use sea_orm::{ActiveValue, DatabaseConnection, Statement, entity::prelude::*};
use sea_orm::{ConnectionTrait, DatabaseTransaction, TransactionTrait};
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

pub fn spawn(
    shared: Shared,
    rx: crossbeam_channel::Receiver<Command>,
) -> std::thread::JoinHandle<()> {
    thread::Builder::new()
        .name("celestial-sync".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker(&shared, rx)));
            match result {
                Ok(Ok(())) => {}
                Ok(Err(message)) => {
                    tracing::error!("sync worker could not start: {message}");
                    shared.dialog(
                        "fatal",
                        tr::tr!("Unable to start synchronization"),
                        message,
                    );
                }
                Err(payload) => {
                    let message = panic_message(payload);
                tracing::error!("sync worker panicked: {message}");
                shared.dialog(
                    "fatal",
                    tr::tr!("Unknown Error"),
                    format!(
                        "{}\n\n{message}",
                        tr::tr!("An unknown error has occurred while running. This is an internal issue with Celestial and should be reported.\n\nThe following backtrace may help with debugging the issue - note that it may contain information such as login tokens/keys, so avoid posting the information publicly:")
                    ),
                );
                }
            }
        })
        .expect("spawn sync worker")
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else {
        "sync worker panicked".into()
    }
}

/// Worker state that outlives a single pass.
#[derive(Default)]
struct Schedule {
    remote_checks: RemoteChecks,
    /// When the earliest item retry is due, by pair.
    retries: HashMap<i32, i64>,
    /// Local observations a quiet watcher vouches for, by pair.
    local_trees: HashMap<i32, LocalTree>,
    /// A pair is waiting for a burst of local events to end.
    settling: bool,
    /// Bytes the person approved uploading despite too little free space
    /// on the remote, by pair.
    space_approved: HashMap<i32, u64>,
    /// When a pair that synchronizes on an interval is next due, by pair.
    intervals: HashMap<i32, Instant>,
    /// Remote listings a provider's change log vouches for.
    changes: Tracker,
    /// Remotes left alone because their provider refuses requests for now.
    limits: Limits,
}

impl Schedule {
    /// Check a pair on the next loop (after a dismissal or a new rule), with
    /// a new listing of its remote folder.
    fn wake(&mut self, id: i32) {
        self.remote_checks.forget(id);
        self.changes.forget(id);
        self.retries.insert(id, store::now());
    }

    /// Whether a pair that synchronizes on an interval may run a pass now.
    /// A pair that has never run one is due at once.
    fn interval_due(&self, id: i32) -> bool {
        self.intervals
            .get(&id)
            .is_none_or(|at| *at <= Instant::now())
    }

    /// The pair ran (or could not run) a pass: wait `wait` before the next.
    fn interval_after(&mut self, id: i32, wait: Duration) {
        self.intervals.insert(id, Instant::now() + wait);
    }

    /// Forget the pair's schedule, so a changed setting takes effect now.
    fn interval_forget(&mut self, id: i32) {
        self.intervals.remove(&id);
    }

    /// The person asked for a pass now: run one on the next loop even if the
    /// pair's interval or remote check is not due.
    fn sync_now(&mut self, id: i32) {
        self.interval_forget(id);
        self.wake(id);
    }
}

fn worker(shared: &Shared, rx: crossbeam_channel::Receiver<Command>) -> Result<(), String> {
    util::migrate_legacy_config().map_err(|err| {
        tr::tr!(
            "Unable to move the configuration from Celeste's former folder [{}].",
            err
        )
    })?;
    let mut config = util::get_config_dir();
    fs::create_dir_all(&config)
        .map_err(|err| tr::tr!("Unable to create Celestial's config directory [{}].", err))?;
    config.push("rclone.conf");
    librclone::initialize();
    librclone::rpc(
        "config/setpath",
        json!({ "path": config.display().to_string() }).to_string(),
    )
    .map_err(|err| format!("Could not set the rclone config path: {err}"))?;
    if let Err(err) = rclone::claim_exit_signals() {
        tracing::warn!("could not settle rclone's signal handling: {err}");
    }
    crate::exit::on_signals();
    super::progress::spawn_meter(shared.clone());

    let mut db_path = util::get_config_dir();
    db_path.push(util::DATABASE_NAME);
    if !db_path.exists() {
        File::create(&db_path)
            .map_err(|err| tr::tr!("Unable to create Celestial's database file [{}].", err))?;
    }
    let db = store::connect(&db_path)
        .map_err(|err| tr::tr!("Unable to connect to database [{}].", err))?;
    store::use_wal(&db);
    backup_before_migration(&db, &db_path)?;
    util::await_future(Migrator::up(&db, None))
        .map_err(|err| tr::tr!("Unable to run database migrations [{}]", err))?;
    let rclone_version = match rclone::version() {
        Ok(version) => version,
        Err(err) => {
            tracing::warn!("could not read the embedded rclone version: {err}");
            "unknown".into()
        }
    };
    tracing::info!("embedded rclone {rclone_version}");

    let mut model = Model::new();
    if let Err(err) = reload_model(&db, &mut model) {
        shared.dialog(
            "error",
            tr::tr!("Unable to read the synchronization settings"),
            err.to_string(),
        );
    }
    shared.publish(&mut model);
    let mut capabilities: HashMap<String, Capabilities> = HashMap::new();

    let mut queue = VecDeque::new();
    let mut prompted_login = false;
    let mut watcher = watch::LocalWatcher::new();
    let mut schedule = Schedule::default();
    // Items waiting for a retry are retried once after a restart.
    if let Err(err) = store::exec(
        &db,
        "UPDATE item_states SET next_attempt = ? WHERE state = 'retrying'",
        vec![store::now().into()],
    ) {
        tracing::warn!("could not schedule retries after the restart: {err}");
    }

    loop {
        pump(&rx, &mut queue);
        apply_deletes(&mut model, &db, &mut queue, shared);
        shared.publish(&mut model);
        apply_between_passes(
            shared,
            &db,
            &mut model,
            &mut queue,
            &mut schedule,
            &mut capabilities,
        );

        // A failed read is not an empty configuration: keep the last known
        // state, report the failure and try again.
        let remotes = match util::await_future(RemotesEntity::find().all(&db)) {
            Ok(remotes) => remotes,
            Err(err) => {
                database_unavailable(shared, &mut model, &err);
                wait_command(&rx, &mut queue, Duration::from_secs(5));
                continue;
            }
        };
        if remotes.is_empty() {
            model.remotes.clear();
            shared.set_tray(&mut model, tr::tr!("Awaiting sync checks..."), "loading");
            if !prompted_login {
                prompted_login = true;
                shared.dialog("login", tr::tr!("Log in"), "");
            }
            wait_command(&rx, &mut queue, Duration::from_millis(400));
            continue;
        }
        prompted_login = false;
        let paused = match store::paused_pairs(&db) {
            Ok(paused) => paused,
            Err(err) => {
                database_unavailable(shared, &mut model, &err);
                wait_command(&rx, &mut queue, Duration::from_secs(5));
                continue;
            }
        };
        let pairs: Vec<(i32, PathBuf)> = match util::await_future(SyncDirsEntity::find().all(&db)) {
            Ok(dirs) => dirs
                .into_iter()
                .filter(|dir| !paused.contains(&dir.id))
                .map(|dir| (dir.id, PathBuf::from(dir.local_path)))
                .collect(),
            Err(err) => {
                database_unavailable(shared, &mut model, &err);
                wait_command(&rx, &mut queue, Duration::from_secs(5));
                continue;
            }
        };
        watcher.sync_pairs(&pairs);

        for remote in remotes {
            pump(&rx, &mut queue);
            apply_deletes(&mut model, &db, &mut queue, shared);
            model.ensure_remote(&remote.name);
            let sync_dirs = match util::await_future(
                SyncDirsEntity::find()
                    .filter(SyncDirsColumn::RemoteId.eq(remote.id))
                    .all(&db),
            ) {
                Ok(dirs) => dirs,
                Err(err) => {
                    database_unavailable(shared, &mut model, &err);
                    continue;
                }
            };
            for dir in &sync_dirs {
                model.ensure_dir(&remote.name, &dir.local_path, &dir.remote_path);
            }
            let sync_dirs: Vec<SyncDirsModel> = sync_dirs
                .into_iter()
                .filter(|dir| !paused.contains(&dir.id))
                .collect();
            if sync_dirs.is_empty() {
                continue;
            }
            // One pair refused means every pair of the remote would be.
            if schedule.limits.waiting(&remote.name) {
                continue;
            }
            if !capabilities.contains_key(&remote.name) {
                // An unreachable remote is probed again on its check
                // schedule, not on every loop.
                if !sync_dirs
                    .iter()
                    .any(|dir| schedule.remote_checks.due(dir.id))
                {
                    continue;
                }
                let probed = capabilities::probe(&db, &remote.name, &rclone_version).or_else(|err| {
                    // Offline: the capabilities recorded earlier still
                    // describe the remote, and the pass reports the outage.
                    match store::load_capabilities(&db, &remote.name) {
                        Ok(Some(caps)) => {
                            tracing::warn!(remote = %remote.name, "could not read capabilities, using the recorded ones: {err}");
                            Ok(caps)
                        }
                        _ => Err(err),
                    }
                });
                match probed {
                    Ok(caps) => {
                        tracing::info!(remote = %remote.name, hash = ?caps.preferred_hash(), ?caps, "remote capabilities");
                        capabilities.insert(remote.name.clone(), caps);
                    }
                    Err(err) if rclone::is_rate_limited(&err) => {
                        for dir in &sync_dirs {
                            show_refusal(shared, &mut model, &remote.name, dir);
                        }
                        refused(
                            shared,
                            &mut model,
                            &mut schedule,
                            &remote.name,
                            &sync_dirs[0],
                            REFUSED_WORK_WAIT,
                        );
                        continue;
                    }
                    Err(err) => {
                        tracing::warn!(remote = %remote.name, "could not read capabilities: {err}");
                        for dir in &sync_dirs {
                            if schedule.remote_checks.due(dir.id) {
                                pair_error(
                                    &mut model,
                                    shared,
                                    &remote.name,
                                    dir,
                                    Some(SyncError::General(
                                        format!("/{}", dir.remote_path),
                                        tr::tr!("The remote could not be reached [{}].", err),
                                    )),
                                );
                                schedule.remote_checks.done(dir.id);
                            }
                        }
                        continue;
                    }
                }
            }
            let caps = capabilities[&remote.name].clone();

            for sync_dir in sync_dirs {
                pump(&rx, &mut queue);
                apply_deletes(&mut model, &db, &mut queue, shared);
                if !matches!(sync_dir.exists(&db), Ok(true)) {
                    continue;
                }
                sync_pair(
                    shared,
                    &db,
                    &mut model,
                    &rx,
                    &mut queue,
                    &remote,
                    &sync_dir,
                    &caps,
                    &mut watcher,
                    &mut schedule,
                );
            }
        }

        let error_count = model.error_dir_count();
        if error_count != 0 {
            model.tray_message = if error_count == 1 {
                tr::tr!("Finished sync checks with 1 error.")
            } else {
                tr::tr!("Finished sync checks with {} errors.", error_count)
            };
            model.tray_phase = "warning".into();
        } else {
            model.tray_message = tr::tr!("Finished sync checks.");
            model.tray_phase = "done".into();
        }
        shared.publish(&mut model);

        let pause = if schedule.settling { 100 } else { 500 };
        schedule.settling = false;
        wait_command(&rx, &mut queue, Duration::from_millis(pause));
    }
}

/// Check one pair and run a pass when its local tree may have changed, its
/// remote check is due, or an item retry is due.
#[allow(clippy::too_many_arguments)]
fn sync_pair(
    shared: &Shared,
    db: &DatabaseConnection,
    model: &mut Model,
    rx: &crossbeam_channel::Receiver<Command>,
    queue: &mut VecDeque<Command>,
    remote: &RemotesModel,
    sync_dir: &SyncDirsModel,
    caps: &Capabilities,
    watcher: &mut watch::LocalWatcher,
    schedule: &mut Schedule,
) {
    let id = sync_dir.id;
    // Before anything is consumed: the pair is still due after the wait.
    if schedule.limits.waiting(&remote.name) {
        return;
    }
    // A pair that synchronizes on an interval runs a pass on its own
    // schedule: local events, which a continuously written file raises every
    // few seconds, and the remote check do not start one.
    let interval = sync_dir.sync_interval_secs.max(0);
    let coarse = interval > 0;
    let interval_wait = Duration::from_secs(u64::try_from(interval).unwrap_or(u64::MAX));
    let interval_wait = interval_wait.min(MAX_SYNC_INTERVAL);
    // Let a burst of writes (an atomic save, an unpacked archive) finish
    // before scanning, up to a maximum delay.
    if !coarse && watcher.settling(id, Instant::now()) {
        schedule.settling = true;
        return;
    }
    let local_quiet = watcher.local_unchanged(id, Path::new(&sync_dir.local_path));
    if !local_quiet {
        schedule.local_trees.remove(&id);
    }
    let retry_due = schedule
        .retries
        .get(&id)
        .is_some_and(|at| *at <= store::now());
    if retry_due {
        schedule.interval_forget(id);
    } else if coarse {
        if !schedule.interval_due(id) {
            return;
        }
    } else if local_quiet && !schedule.remote_checks.due(id) {
        return;
    }
    let names = (&sync_dir.local_path, &sync_dir.remote_path);
    // Ask what changed before listing, so a change made meanwhile is in the
    // next answer.
    let listing = match schedule.changes.poll(&remote.name) {
        Poll::Current => schedule.changes.listing(id, &remote.name, names.1),
        Poll::RateLimited => {
            refused(
                shared,
                model,
                schedule,
                &remote.name,
                sync_dir,
                REFUSED_POLL_WAIT,
            );
            return;
        }
        Poll::Unknown => None,
    };
    // A listing is kept only by a pass that found nothing to do, so with no
    // change on either side there is still nothing to do.
    if listing.is_some() && local_quiet && !retry_due && !coarse {
        schedule.remote_checks.done(id);
        schedule.limits.accepted(&remote.name);
        model.set_pair_error(&remote.name, names.0, names.1, None);
        model.mark_finished(&remote.name, names.0, names.1);
        return;
    }
    let root = match pair_roots(db, remote, sync_dir, model, shared, listing.is_some()) {
        Ok(root) => root,
        Err(unavailable) => {
            schedule.changes.forget(id);
            schedule.local_trees.remove(&id);
            if unavailable == Unavailable::Refused {
                refused(
                    shared,
                    model,
                    schedule,
                    &remote.name,
                    sync_dir,
                    REFUSED_WORK_WAIT,
                );
                return;
            }
            schedule.remote_checks.done(id);
            // An unavailable folder is checked again soon, not a whole
            // interval from now: the drive may still be mounting.
            if coarse {
                schedule.interval_after(id, interval_wait.min(REMOTE_CHECK_INTERVAL));
            }
            return;
        }
    };
    shared.set_tray(model, tr::tr!("Syncing '{}'...", remote.name), "syncing");
    model.set_phase(&remote.name, names.0, names.1, "syncing");
    model.set_status(
        &remote.name,
        names.0,
        names.1,
        tr::tr!("Checking for changes..."),
    );
    shared.publish(model);

    let cached = if local_quiet {
        schedule.local_trees.remove(&id)
    } else {
        None
    };
    let full_scan = cached.is_none();
    let pair = Pair {
        db,
        remote,
        dir: sync_dir,
        caps,
    };
    let mut hooks = WorkerHooks {
        shared,
        db,
        model: &mut *model,
        rx,
        queue: &mut *queue,
        remote_name: &remote.name,
        sync_dir,
        last_progress: None,
        space_approved: schedule.space_approved.get(&id).copied().unwrap_or(0),
    };
    let started = Instant::now();
    // Count this pass's transfers in their own stats group, from zero.
    let group = super::progress::group_name(id);
    rclone::delete_group_stats(&group);
    rclone::sync::set_stats_group(Some(group.clone()));
    let listed = listing.is_none();
    let refusals = rclone::sync::RATE_LIMITED.load(Ordering::Relaxed);
    let result = pass::run(&pair, &mut hooks, cached, listing);
    let was_refused = rclone::sync::RATE_LIMITED.load(Ordering::Relaxed) != refusals;
    rclone::sync::set_stats_group(None);
    shared.progress.end(id);
    rclone::delete_group_stats(&group);
    schedule.remote_checks.done_after(id, started.elapsed());
    if coarse {
        // The next pass is due a whole interval from now, however long this
        // one took: a file that takes hours to upload does not queue the
        // next pass behind it.
        schedule.interval_after(id, interval_wait);
    }
    let waiting_for_space = matches!(&result, Ok(report) if report.space.is_some());
    if let Ok(Some((name, _))) = store::internal_dir(db, id) {
        watcher.ignore_internal(id, Path::new(&sync_dir.local_path).join(name));
    }
    // A full scan lists the folders it included: watch exactly those.
    if let (
        true,
        Ok(pass::Report {
            local_tree: Some(tree),
            ..
        }),
    ) = (full_scan, &result)
    {
        let root = Path::new(&sync_dir.local_path);
        let folders = tree
            .items
            .iter()
            .filter(|(_, meta)| meta.is_dir)
            .map(|(rel, _)| root.join(rel))
            .collect();
        watcher.watch_folders(id, root, folders);
    }
    // Anything the pass did on the remote made the listing it used outdated.
    match &result {
        Ok(report) if report.settled() && report.stats.rpc_calls == u64::from(listed) => {
            if listed {
                schedule.changes.keep(
                    id,
                    &remote.name,
                    names.1,
                    root.as_deref(),
                    report.listing.clone(),
                    |path| {
                        let item = rclone::sync::stat(&remote.name, path).ok()??;
                        item.id
                    },
                );
            }
        }
        _ => schedule.changes.forget(id),
    }
    if !was_refused {
        schedule.limits.accepted(&remote.name);
    }
    match result {
        Err(message) if rclone::is_rate_limited(&message) => {
            // Not checked yet: due again as soon as the wait is over.
            schedule.remote_checks.forget(id);
            schedule.interval_forget(id);
            refused(
                shared,
                model,
                schedule,
                &remote.name,
                sync_dir,
                REFUSED_WORK_WAIT,
            );
            return;
        }
        Err(message) => {
            tracing::warn!(pair = %sync_dir.local_path, "pass stopped: {message}");
            pair_error(
                model,
                shared,
                &remote.name,
                sync_dir,
                Some(SyncError::General(sync_dir.local_path.clone(), message)),
            );
        }
        Ok(report) if report.aborted => return,
        Ok(pass::Report {
            space: Some(shortage),
            ..
        }) => {
            pair_error(
                model,
                shared,
                &remote.name,
                sync_dir,
                Some(SyncError::Space {
                    needed: shortage.needed,
                    free: shortage.free,
                }),
            );
        }
        Ok(report) => {
            model.set_pair_error(&remote.name, names.0, names.1, None);
            model.set_issues(&remote.name, names.0, names.1, report.issues.clone());
            match report.next_retry {
                Some(at) => schedule.retries.insert(id, at),
                None => schedule.retries.remove(&id),
            };
            if report.settled() {
                // Only a full local observation restarts the full-scan clock.
                if full_scan {
                    watcher.mark_verified(id);
                }
                if let Some(tree) = report.local_tree {
                    schedule.local_trees.insert(id, tree);
                }
            }
        }
    }
    if matches!(sync_dir.exists(db), Ok(true)) {
        refresh_recovery(model, &pair);
        model.mark_finished(&remote.name, names.0, names.1);
        if waiting_for_space {
            model.set_status(
                &remote.name,
                names.0,
                names.1,
                tr::tr!("Waiting for space on the remote."),
            );
        }
        shared.publish(model);
    }
    // Some items were refused and wait for their retry: leave the provider
    // alone meanwhile.
    if was_refused {
        schedule.limits.refused(&remote.name, REFUSED_WORK_WAIT);
    }
}

/// The first wait after a refused question about changes. It is a single
/// request, so asking again soon costs little.
const REFUSED_POLL_WAIT: Duration = Duration::from_secs(5);

/// The first wait after refused work, which rclone already retried.
const REFUSED_WORK_WAIT: Duration = Duration::from_secs(60);

/// How long a provider may keep refusing before it is shown as a problem.
const REFUSED_GRACE: Duration = Duration::from_secs(3600);

/// The provider refuses requests for now: leave the remote alone for a while.
/// A short wait is not worth showing, and only a long series is an error.
fn refused(
    shared: &Shared,
    model: &mut Model,
    schedule: &mut Schedule,
    remote: &str,
    sync_dir: &SyncDirsModel,
    first: Duration,
) {
    let (wait, refusing_for) = schedule.limits.refused(remote, first);
    tracing::info!(remote, pair = %sync_dir.local_path, ?wait, "the provider is limiting requests; waiting");
    if refusing_for >= REFUSED_GRACE {
        pair_error(
            model,
            shared,
            remote,
            sync_dir,
            Some(SyncError::General(
                sync_dir.local_path.clone(),
                tr::tr!(
                    "The provider has been refusing requests for over an hour because there are too many of them. Celestial keeps trying."
                ),
            )),
        );
    } else if wait >= REFUSED_WORK_WAIT {
        show_refusal(shared, model, remote, sync_dir);
    }
}

fn show_refusal(shared: &Shared, model: &mut Model, remote: &str, sync_dir: &SyncDirsModel) {
    let (local, path) = (&sync_dir.local_path, &sync_dir.remote_path);
    model.set_phase(remote, local, path, "loading");
    model.set_status(
        remote,
        local,
        path,
        tr::tr!("The provider is limiting requests. Trying again in a few minutes..."),
    );
    shared.publish(model);
}

/// Show the pair's preserved versions so they can be restored.
fn refresh_recovery(model: &mut Model, pair: &Pair) {
    let items = match pass::recovery_list(pair) {
        Ok(items) => items,
        Err(err) => {
            tracing::warn!("could not list preserved versions: {err}");
            return;
        }
    };
    let values = items
        .iter()
        .take(50)
        .map(|item| {
            json!({
                "id": item.id,
                "rel": item.rel,
                "side": item.side,
                "reason": item.reason,
                "size": item.size,
                "when": super::observe::Stamp::new(item.created_at, 0).to_string(),
            })
        })
        .collect();
    model.set_recovery(
        &pair.remote.name,
        &pair.dir.local_path,
        &pair.dir.remote_path,
        values,
    );
    match store::keep_versions_days(pair.db, pair.dir.id) {
        Ok(days) => {
            model.set_keep_days(
                &pair.remote.name,
                &pair.dir.local_path,
                &pair.dir.remote_path,
                days,
            );
        }
        Err(err) => tracing::warn!("could not read how long versions are kept: {err}"),
    }
    match store::recovery_max_bytes(pair.db, pair.dir.id) {
        Ok(bytes) => {
            model.set_recovery_max_bytes(
                &pair.remote.name,
                &pair.dir.local_path,
                &pair.dir.remote_path,
                bytes,
            );
        }
        Err(err) => tracing::warn!("could not read the preserved-version size limit: {err}"),
    }
    match store::sync_interval_secs(pair.db, pair.dir.id) {
        Ok(secs) => {
            model.set_sync_interval_secs(
                &pair.remote.name,
                &pair.dir.local_path,
                &pair.dir.remote_path,
                secs,
            );
        }
        Err(err) => tracing::warn!("could not read the synchronization interval: {err}"),
    }
}

struct WorkerHooks<'a> {
    shared: &'a Shared,
    db: &'a DatabaseConnection,
    model: &'a mut Model,
    rx: &'a crossbeam_channel::Receiver<Command>,
    queue: &'a mut VecDeque<Command>,
    remote_name: &'a str,
    sync_dir: &'a SyncDirsModel,
    /// When progress was last published; ordinary progress is throttled.
    last_progress: Option<Instant>,
    /// Upload bytes approved despite too little free space on the remote.
    space_approved: u64,
}

/// Ordinary progress is published at most this often; errors, conflicts,
/// and stop are not throttled.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(150);

impl pass::Hooks for WorkerHooks<'_> {
    fn checkpoint(&mut self) -> bool {
        pump(self.rx, self.queue);
        let mut kept = VecDeque::new();
        let mut resumed = false;
        while let Some(cmd) = self.queue.pop_front() {
            match cmd {
                Command::DeleteRemote(name) => self.model.remote_deletions.push(name),
                Command::StopDir {
                    remote,
                    local,
                    remote_path,
                } => self.model.dir_deletions.push((remote, local, remote_path)),
                Command::SaveExclusions { local, text } => {
                    save_exclusions(self.shared, &local, &text);
                }
                // Start the pair now so the window shows it waiting, not
                // paused, until this pass ends. The command stays queued:
                // between passes it wakes the pair.
                Command::ResumeDir {
                    remote,
                    local,
                    remote_path,
                } => {
                    resumed |= resume_pair(
                        self.shared,
                        self.db,
                        self.model,
                        &remote,
                        &local,
                        &remote_path,
                    )
                    .is_some();
                    kept.push_back(Command::ResumeDir {
                        remote,
                        local,
                        remote_path,
                    });
                }
                other => kept.push_back(other),
            }
        }
        *self.queue = kept;
        let deleted =
            !self.model.dir_deletions.is_empty() || !self.model.remote_deletions.is_empty();
        process_deletions(self.model, self.db, self.shared);
        if resumed || deleted {
            self.shared.publish(self.model);
        }
        // Stop before any further write once the pair is gone.
        matches!(self.sync_dir.exists(self.db), Ok(true))
    }

    fn progress(&mut self, text: String) {
        let changed = self.model.set_status(
            self.remote_name,
            &self.sync_dir.local_path,
            &self.sync_dir.remote_path,
            text,
        );
        if changed {
            self.publish_throttled();
        }
    }

    fn plan(&mut self, plan: &super::progress::Plan) {
        if plan.files() > 0 || plan.removals > 0 {
            tracing::info!(pair = %self.sync_dir.local_path, ?plan, "pass plan");
        } else {
            tracing::debug!(pair = %self.sync_dir.local_path, ?plan, "pass plan");
        }
        self.shared.progress.start(
            self.sync_dir.id,
            self.remote_name,
            &self.sync_dir.local_path,
            &self.sync_dir.remote_path,
            *plan,
        );
    }

    fn space_approved(&self, bytes: u64) -> bool {
        bytes <= self.space_approved
    }

    fn item_started(&mut self, rel: &str) {
        self.shared.progress.started(self.sync_dir.id, rel);
    }

    fn item_finished(&mut self, rel: &str, files: u64, bytes: u64) {
        self.shared
            .progress
            .finished(self.sync_dir.id, rel, files, bytes);
    }

    fn activity(&mut self, activity: &store::Activity) {
        self.model.push_recent(
            self.remote_name,
            &self.sync_dir.local_path,
            &self.sync_dir.remote_path,
            model::activity_json(&self.sync_dir.local_path, activity),
        );
        self.publish_throttled();
    }
}

impl WorkerHooks<'_> {
    fn publish_throttled(&mut self) {
        let due = self
            .last_progress
            .is_none_or(|at| at.elapsed() >= PROGRESS_INTERVAL);
        if due {
            self.last_progress = Some(Instant::now());
            self.shared.publish(self.model);
        }
    }
}

fn pair_error(
    model: &mut Model,
    shared: &Shared,
    remote: &str,
    sync_dir: &SyncDirsModel,
    error: Option<SyncError>,
) {
    model.set_pair_error(remote, &sync_dir.local_path, &sync_dir.remote_path, error);
    if model.error_dir_count() != 0 {
        model.tray_phase = "warning".into();
    }
    shared.publish(model);
}

fn reload_model(db: &DatabaseConnection, model: &mut Model) -> Result<(), DbErr> {
    let remotes = util::await_future(RemotesEntity::find().all(db))?;
    for remote in remotes {
        model.ensure_remote(&remote.name);
        let dirs = util::await_future(
            SyncDirsEntity::find()
                .filter(SyncDirsColumn::RemoteId.eq(remote.id))
                .all(db),
        )?;
        let paused = store::paused_pairs(db)?;
        for dir in dirs {
            model.ensure_dir(&remote.name, &dir.local_path, &dir.remote_path);
            model.set_paused(
                &remote.name,
                &dir.local_path,
                &dir.remote_path,
                paused.contains(&dir.id),
            );
            model.set_recovery_max_bytes(
                &remote.name,
                &dir.local_path,
                &dir.remote_path,
                dir.recovery_max_bytes,
            );
            model.set_sync_interval_secs(
                &remote.name,
                &dir.local_path,
                &dir.remote_path,
                dir.sync_interval_secs,
            );
            let recent = store::recent_activity(db, dir.id, model::RECENT_SHOWN as i64)?
                .iter()
                .map(|activity| model::activity_json(&dir.local_path, activity))
                .collect();
            model.set_recent(&remote.name, &dir.local_path, &dir.remote_path, recent);
        }
    }
    Ok(())
}

/// Copy the database aside before a schema change. A failed copy stops the
/// upgrade rather than migrating without a way back.
fn backup_before_migration(db: &DatabaseConnection, db_path: &Path) -> Result<(), String> {
    let pending = util::await_future(Migrator::get_pending_migrations(db))
        .map_err(|err| tr::tr!("Unable to run database migrations [{}]", err))?;
    let applied = util::await_future(Migrator::get_applied_migrations(db))
        .map_err(|err| tr::tr!("Unable to run database migrations [{}]", err))?;
    if pending.is_empty() || applied.is_empty() {
        return Ok(());
    }
    let backup = db_path.with_extension(format!("db.before-upgrade-{}", store::now()));
    store::copy_database(db, db_path, &backup).map_err(|err| {
        tr::tr!(
            "Unable to back up the database before upgrading it [{}].",
            err
        )
    })?;
    tracing::info!(backup = %backup.display(), "database backed up before migration");
    Ok(())
}

fn database_unavailable(shared: &Shared, model: &mut Model, err: &DbErr) {
    tracing::error!("database read failed: {err}");
    shared.set_tray(
        model,
        tr::tr!("Synchronization paused: the database could not be read."),
        "warning",
    );
}

fn pump(rx: &crossbeam_channel::Receiver<Command>, queue: &mut VecDeque<Command>) {
    while let Ok(cmd) = rx.try_recv() {
        queue.push_back(cmd);
    }
}

fn wait_command(
    rx: &crossbeam_channel::Receiver<Command>,
    queue: &mut VecDeque<Command>,
    dur: Duration,
) -> bool {
    match rx.recv_timeout(dur) {
        Ok(cmd) => {
            queue.push_back(cmd);
            pump(rx, queue);
            true
        }
        Err(_) => false,
    }
}

fn apply_deletes(
    model: &mut Model,
    db: &DatabaseConnection,
    queue: &mut VecDeque<Command>,
    shared: &Shared,
) {
    let mut kept = VecDeque::new();
    while let Some(cmd) = queue.pop_front() {
        match cmd {
            Command::DeleteRemote(name) => model.remote_deletions.push(name),
            Command::StopDir {
                remote,
                local,
                remote_path,
            } => model.dir_deletions.push((remote, local, remote_path)),
            other => kept.push_back(other),
        }
    }
    *queue = kept;
    process_deletions(model, db, shared);
}

fn process_deletions(model: &mut Model, db: &DatabaseConnection, shared: &Shared) {
    while !model.dir_deletions.is_empty() {
        let (remote_name, local, remote_path) = model.dir_deletions.remove(0);
        let result: Result<(), DbErr> = util::await_future(async {
            let tx = db.begin().await?;
            if let Some(remote) = RemotesEntity::find()
                .filter(RemotesColumn::Name.eq(remote_name.as_str()))
                .one(&tx)
                .await?
            {
                if let Some(dir) = SyncDirsEntity::find()
                    .filter(SyncDirsColumn::RemoteId.eq(remote.id))
                    .filter(SyncDirsColumn::LocalPath.eq(local.as_str()))
                    .filter(SyncDirsColumn::RemotePath.eq(remote_path.as_str()))
                    .one(&tx)
                    .await?
                {
                    forget_pair_state(&tx, dir.id).await?;
                    dir.delete(&tx).await?;
                }
            }
            tx.commit().await
        });
        match result {
            Ok(()) => {
                model.remove_dir(&remote_name, &local, &remote_path);
                note_preserved(db, shared, &remote_name, &local);
            }
            Err(err) => shared.dialog("error", "Could not stop synchronization", err.to_string()),
        }
    }
    while !model.remote_deletions.is_empty() {
        let remote_name = model.remote_deletions.remove(0);
        let result: Result<(), DbErr> = util::await_future(async {
            let tx = db.begin().await?;
            if let Some(remote) = RemotesEntity::find()
                .filter(RemotesColumn::Name.eq(remote_name.as_str()))
                .one(&tx)
                .await?
            {
                let dirs = SyncDirsEntity::find()
                    .filter(SyncDirsColumn::RemoteId.eq(remote.id))
                    .all(&tx)
                    .await?;
                for dir in dirs {
                    forget_pair_state(&tx, dir.id).await?;
                    dir.delete(&tx).await?;
                }
                remote.delete(&tx).await?;
            }
            tx.commit().await
        });
        match result {
            Ok(()) => {
                model.remove_remote(&remote_name);
                if let Err(err) = rclone::sync::delete_config(&remote_name) {
                    shared.dialog("error", "Could not remove remote configuration", err.error);
                }
            }
            Err(err) => shared.dialog("error", "Could not remove remote", err.to_string()),
        }
    }
}

/// Stopping a pair keeps its preserved versions; say where they are.
fn note_preserved(db: &DatabaseConnection, shared: &Shared, remote: &str, local: &str) {
    let count = store::query(
        db,
        "SELECT COUNT(*) AS n FROM recovery_items WHERE remote_name = ? AND local_root = ? AND pruned_at IS NULL",
        vec![remote.into(), local.into()],
    )
    .ok()
    .and_then(|rows| rows.first().and_then(|row| row.try_get::<i64>("", "n").ok()))
    .unwrap_or(0);
    if count > 0 {
        shared.dialog(
            "info",
            tr::tr!("Preserved versions were kept"),
            tr::tr!(
                "{} preserved versions of this folder remain in its '.celestial-' folder and in '{}:{}'. They are not deleted automatically.",
                count,
                remote,
                super::recovery::REMOTE_RECOVERY_ROOT
            ),
        );
    }
}

/// Give a server a new name. Its rclone configuration, its record, and the
/// records that name it move together; the folders it syncs keep going,
/// because they refer to the server by number, not by name.
fn rename_remote(
    shared: &Shared,
    db: &DatabaseConnection,
    model: &mut Model,
    capabilities: &mut HashMap<String, Capabilities>,
    from: &str,
    to: &str,
) {
    if let Err(err) = login::validate::validate_rename(from, to) {
        shared.dialog("error", tr::tr!("Could not rename the server"), err);
        return;
    }
    let known = match util::await_future(RemotesEntity::find().all(db)) {
        Ok(remotes) => remotes,
        Err(err) => {
            database_unavailable(shared, model, &err);
            return;
        }
    };
    let Some(remote) = known.iter().find(|remote| remote.name == from) else {
        shared.dialog(
            "error",
            tr::tr!("Could not rename the server"),
            tr::tr!("[{from}] is not one of your servers any more."),
        );
        return;
    };
    if known.iter().any(|other| other.name == to) {
        shared.dialog(
            "error",
            tr::tr!("Could not rename the server"),
            tr::tr!("Name already exists."),
        );
        return;
    }
    let remote_id = remote.id;
    // The configuration moves first: a name rclone refuses costs nothing,
    // while a database left half-renamed would leave the server unusable.
    if let Err(err) = rclone::sync::rename_config(from, to) {
        shared.dialog("error", tr::tr!("Could not rename the server"), err.error);
        return;
    }
    let moved = store::in_transaction(db, |tx| {
        store::exec(
            tx,
            "UPDATE remotes SET name = ? WHERE id = ?",
            vec![to.into(), remote_id.into()],
        )?;
        // Records that name the server, not the row it points at.
        for table in ["remote_capabilities", "recovery_items"] {
            store::exec(
                tx,
                &format!("UPDATE {table} SET remote_name = ? WHERE remote_name = ?"),
                vec![to.into(), from.into()],
            )?;
        }
        Ok(())
    });
    match moved {
        Ok(()) => {
            model.rename_remote(from, to);
            if let Some(caps) = capabilities.remove(from) {
                capabilities.insert(to.to_owned(), caps);
            }
            shared.publish(model);
            shared.dialog("rename-ok", "", to.to_owned());
        }
        Err(err) => {
            // The records kept the old name, so the configuration must too.
            if let Err(restore) = rclone::sync::rename_config(to, from) {
                tracing::error!(
                    "could not put the name [{from}] back on a server that failed to rename: {}",
                    restore.error
                );
            }
            shared.dialog(
                "error",
                tr::tr!("Could not rename the server"),
                err.to_string(),
            );
        }
    }
}

async fn forget_pair_state(tx: &DatabaseTransaction, sync_dir_id: i32) -> Result<(), DbErr> {
    // Recovery records and incomplete operations are kept: they are keyed by
    // the pair's identity so preserved versions are never silently dropped.
    SyncItemsEntity::delete_many()
        .filter(SyncItemsColumn::SyncDirId.eq(sync_dir_id))
        .exec(tx)
        .await?;
    tx.execute(Statement::from_sql_and_values(
        sea_orm::DbBackend::Sqlite,
        "DELETE FROM item_states WHERE sync_dir_id = ?",
        vec![sync_dir_id.into()],
    ))
    .await?;
    tx.execute(Statement::from_sql_and_values(
        sea_orm::DbBackend::Sqlite,
        "DELETE FROM sync_activity WHERE sync_dir_id = ?",
        vec![sync_dir_id.into()],
    ))
    .await?;
    Ok(())
}

fn find_pair(
    db: &DatabaseConnection,
    remote: &str,
    local: &str,
    remote_path: &str,
) -> Option<(RemotesModel, SyncDirsModel)> {
    let remote = util::await_future(
        RemotesEntity::find()
            .filter(RemotesColumn::Name.eq(remote))
            .one(db),
    )
    .ok()
    .flatten()?;
    let dir = util::await_future(
        SyncDirsEntity::find()
            .filter(SyncDirsColumn::RemoteId.eq(remote.id))
            .filter(SyncDirsColumn::LocalPath.eq(local))
            .filter(SyncDirsColumn::RemotePath.eq(remote_path))
            .one(db),
    )
    .ok()
    .flatten()?;
    Some((remote, dir))
}

/// The capabilities of a remote, probing it when they are not known yet.
fn caps_for(
    db: &DatabaseConnection,
    capabilities: &mut HashMap<String, Capabilities>,
    remote: &str,
) -> Result<Capabilities, String> {
    if let Some(caps) = capabilities.get(remote) {
        return Ok(caps.clone());
    }
    let caps = match capabilities::probe(db, remote, "unknown") {
        Ok(caps) => caps,
        // Offline: the capabilities recorded earlier still describe it.
        Err(err) => store::load_capabilities(db, remote)
            .map_err(|db_err| db_err.to_string())?
            .ok_or(err)?,
    };
    capabilities.insert(remote.to_owned(), caps.clone());
    Ok(caps)
}

fn apply_between_passes(
    shared: &Shared,
    db: &DatabaseConnection,
    model: &mut Model,
    queue: &mut VecDeque<Command>,
    schedule: &mut Schedule,
    capabilities: &mut HashMap<String, Capabilities>,
) {
    while let Some(cmd) = queue.pop_front() {
        match cmd {
            Command::DeleteRemote(name) => {
                model.remote_deletions.push(name);
                process_deletions(model, db, shared);
            }
            Command::RenameRemote { from, to } => {
                rename_remote(shared, db, model, capabilities, &from, &to);
            }
            Command::StopDir {
                remote,
                local,
                remote_path,
            } => {
                model.dir_deletions.push((remote, local, remote_path));
                process_deletions(model, db, shared);
            }
            Command::SaveExclusions { local, text } => save_exclusions(shared, &local, &text),
            Command::ResumeDir {
                remote,
                local,
                remote_path,
            } => {
                if let Some(id) = resume_pair(shared, db, model, &remote, &local, &remote_path) {
                    schedule.wake(id);
                }
            }
            Command::ListDirs { remote, path } => {
                let listing = list_dir_names(&remote, &path);
                let (dirs, error) = match listing {
                    Ok(dirs) => (dirs, None),
                    Err(err) => (Vec::new(), Some(err)),
                };
                let json = serde_json::json!({
                    "remote": remote,
                    "path": path,
                    "dirs": dirs,
                    "error": error,
                });
                let _ = shared
                    .notices
                    .send(super::Notice::Folders(json.to_string()));
            }
            Command::AddDir {
                remote,
                local,
                remote_path,
            } => add_dir(shared, db, model, &remote, &local, &remote_path),
            Command::SubmitLogin(req) => {
                schedule.changes.forget_remote(&req.name);
                schedule.limits.accepted(&req.name);
                submit_login(shared, db, model, req);
            }
            Command::DismissError {
                remote,
                local,
                remote_path,
                id,
            } => dismiss_error(db, model, schedule, &remote, &local, &remote_path, id),
            Command::ActivateError {
                remote,
                local,
                remote_path,
                id,
            } => activate_error(
                shared,
                db,
                model,
                capabilities,
                &remote,
                &local,
                &remote_path,
                id,
            ),
            Command::ConfirmDeletion {
                remote,
                local,
                remote_path,
                id,
                token,
            } => {
                let result = find_pair(db, &remote, &local, &remote_path)
                    .ok_or_else(|| tr::tr!("The synced folder no longer exists."))
                    .and_then(|(remote, dir)| {
                        let caps = caps_for(db, capabilities, &remote.name)?;
                        let id = i64::try_from(id).map_err(|err| err.to_string())?;
                        let record = store::conflict_by_id(db, dir.id, id)
                            .map_err(|err| err.to_string())?
                            .ok_or_else(|| tr::tr!("This item was already resolved."))?;
                        let pair = Pair {
                            db,
                            remote: &remote,
                            dir: &dir,
                            caps: &caps,
                        };
                        pass::delete_everywhere(&pair, &record.rel, &token)?;
                        store::acknowledge_conflict(db, dir.id, id)
                            .map_err(|err| err.to_string())?;
                        schedule.wake(dir.id);
                        refresh_recovery(model, &pair);
                        Ok(record.rel)
                    });
                match result {
                    Ok(rel) => shared.dialog(
                        "info",
                        tr::tr!("Deleted"),
                        tr::tr!(
                            "'{}' was deleted on both sides. Both versions were preserved and can be restored.",
                            rel
                        ),
                    ),
                    Err(err) => shared.dialog("error", tr::tr!("Nothing was deleted"), err),
                }
            }
            Command::Restore {
                remote,
                local,
                remote_path,
                recovery_id,
            } => {
                let result = find_pair(db, &remote, &local, &remote_path)
                    .ok_or_else(|| tr::tr!("The synced folder no longer exists."))
                    .and_then(|(remote, dir)| {
                        let caps = caps_for(db, capabilities, &remote.name)?;
                        let pair = Pair {
                            db,
                            remote: &remote,
                            dir: &dir,
                            caps: &caps,
                        };
                        let rel = pass::restore(&pair, recovery_id)?;
                        schedule.wake(dir.id);
                        refresh_recovery(model, &pair);
                        Ok(rel)
                    });
                match result {
                    Ok(rel) => shared.dialog(
                        "info",
                        tr::tr!("Restored"),
                        tr::tr!(
                            "'{}' was restored; the version it replaced was preserved. The restored version is synchronized next.",
                            rel
                        ),
                    ),
                    Err(err) => shared.dialog("error", tr::tr!("Nothing was restored"), err),
                }
            }
            Command::DiscardVersion {
                remote,
                local,
                remote_path,
                recovery_id,
            } => {
                let result = find_pair(db, &remote, &local, &remote_path)
                    .ok_or_else(|| tr::tr!("The synced folder no longer exists."))
                    .and_then(|(remote, dir)| {
                        let caps = caps_for(db, capabilities, &remote.name)?;
                        let pair = Pair {
                            db,
                            remote: &remote,
                            dir: &dir,
                            caps: &caps,
                        };
                        let result = pass::discard(&pair, recovery_id);
                        refresh_recovery(model, &pair);
                        result
                    });
                if let Err(err) = result {
                    shared.dialog("error", tr::tr!("Nothing was deleted"), err);
                }
            }
            Command::DiscardAllVersions {
                remote,
                local,
                remote_path,
            } => {
                let result = find_pair(db, &remote, &local, &remote_path)
                    .ok_or_else(|| tr::tr!("The synced folder no longer exists."))
                    .and_then(|(remote, dir)| {
                        let caps = caps_for(db, capabilities, &remote.name)?;
                        let pair = Pair {
                            db,
                            remote: &remote,
                            dir: &dir,
                            caps: &caps,
                        };
                        let result = pass::discard_all(&pair);
                        refresh_recovery(model, &pair);
                        result
                    });
                match result {
                    Ok((_, 0)) => {}
                    Ok((_, kept)) => shared.dialog(
                        "info",
                        tr::tr!("Some versions were kept"),
                        tr::tr!(
                            "{} preserved versions belong to an unresolved conflict or an unfinished operation and were kept.",
                            kept
                        ),
                    ),
                    Err(err) => shared.dialog("error", tr::tr!("Not everything was deleted"), err),
                }
            }
            Command::SetKeepVersions {
                remote,
                local,
                remote_path,
                days,
            } => {
                let result = find_pair(db, &remote, &local, &remote_path)
                    .ok_or_else(|| tr::tr!("The synced folder no longer exists."))
                    .and_then(|(_, dir)| {
                        store::set_keep_versions_days(db, dir.id, days)
                            .map_err(|err| err.to_string())?;
                        model.set_keep_days(&remote, &local, &remote_path, days.max(0));
                        // The next pass applies the new retention.
                        schedule.wake(dir.id);
                        Ok(())
                    });
                if let Err(err) = result {
                    shared.dialog("error", tr::tr!("The setting was not saved"), err);
                }
            }
            Command::SetRecoveryMax {
                remote,
                local,
                remote_path,
                megabytes,
            } => {
                let result = find_pair(db, &remote, &local, &remote_path)
                    .ok_or_else(|| tr::tr!("The synced folder no longer exists."))
                    .and_then(|(_, dir)| {
                        let bytes = megabytes.max(0).saturating_mul(1_000_000);
                        store::set_recovery_max_bytes(db, dir.id, bytes)
                            .map_err(|err| err.to_string())?;
                        model.set_recovery_max_bytes(&remote, &local, &remote_path, bytes);
                        Ok(())
                    });
                if let Err(err) = result {
                    shared.dialog("error", tr::tr!("The setting was not saved"), err);
                }
            }
            Command::SetSyncInterval {
                remote,
                local,
                remote_path,
                seconds,
            } => {
                let result = find_pair(db, &remote, &local, &remote_path)
                    .ok_or_else(|| tr::tr!("The synced folder no longer exists."))
                    .and_then(|(_, dir)| {
                        let secs = seconds
                            .max(0)
                            .min(i64::try_from(MAX_SYNC_INTERVAL.as_secs()).unwrap_or(i64::MAX));
                        store::set_sync_interval_secs(db, dir.id, secs)
                            .map_err(|err| err.to_string())?;
                        model.set_sync_interval_secs(&remote, &local, &remote_path, secs);
                        // The new schedule takes effect now: the pair is
                        // checked once and then waits its interval.
                        schedule.interval_forget(dir.id);
                        schedule.wake(dir.id);
                        Ok(())
                    });
                if let Err(err) = result {
                    shared.dialog("error", tr::tr!("The setting was not saved"), err);
                }
            }
            Command::SyncNow {
                remote,
                local,
                remote_path,
            } => match find_pair(db, &remote, &local, &remote_path) {
                Some((_, dir)) => {
                    schedule.sync_now(dir.id);
                    schedule.limits.try_now(&remote);
                    // Other pairs may run first: show the request was taken.
                    model.set_status(&remote, &local, &remote_path, tr::tr!("Waiting to sync..."));
                }
                None => shared.dialog(
                    "error",
                    tr::tr!("Nothing was synchronized"),
                    tr::tr!("The synced folder no longer exists."),
                ),
            },
            Command::StatsDir {
                remote,
                local,
                remote_path,
            } => {
                super::measure::request(shared, remote, local, remote_path);
            }
        }
        shared.publish(model);
    }
}

/// Write a pair's exclusions; the window says when they are saved.
fn save_exclusions(shared: &Shared, local: &str, text: &str) {
    match model::write_exclusions(local, text) {
        Ok(()) => shared.dialog("exclusions-saved", "", local),
        Err(err) => shared.dialog("error", tr::tr!("File/Folder Exclusions"), err),
    }
}

/// Start a pair that was added paused. Returns its id once it is started.
fn resume_pair(
    shared: &Shared,
    db: &DatabaseConnection,
    model: &mut Model,
    remote: &str,
    local: &str,
    remote_path: &str,
) -> Option<i32> {
    let (_, dir) = find_pair(db, remote, local, remote_path)?;
    match store::set_paused(db, dir.id, false) {
        Ok(()) => {
            model.set_paused(remote, local, remote_path, false);
            Some(dir.id)
        }
        Err(err) => {
            shared.dialog(
                "error",
                tr::tr!("Unable to start synchronization"),
                err.to_string(),
            );
            None
        }
    }
}

/// Dismissing an item retries it on the next loop; dismissing a pair problem
/// checks the pair again.
fn dismiss_error(
    db: &DatabaseConnection,
    model: &mut Model,
    schedule: &mut Schedule,
    remote: &str,
    local: &str,
    remote_path: &str,
    id: u64,
) {
    let Some(dismissed) = model.dismiss_error(remote, local, remote_path, id) else {
        return;
    };
    let Some((_, sync_dir)) = find_pair(db, remote, local, remote_path) else {
        return;
    };
    let result = match &dismissed.error {
        SyncError::Item { rel, state, .. } if state == store::RETRYING => {
            store::retry_now(db, sync_dir.id, rel)
        }
        // A limitation (symlink, special file, non-UTF-8 name, leftover
        // partial) can never be synchronized. Dismissing it remembers the
        // item, so the next pass does not report it again.
        SyncError::Item {
            rel, state, reason, ..
        } if *state == store::BLOCKED && super::observe::is_limitation(reason) => {
            store::dismiss_item(db, sync_dir.id, rel)
        }
        SyncError::Item { rel, .. } => store::clear_item_state(db, sync_dir.id, rel),
        SyncError::Conflict { id, .. } => {
            store::acknowledge_conflict(db, sync_dir.id, *id).map(|_| ())
        }
        SyncError::General(..) => Ok(()),
        SyncError::Space { needed, .. } => {
            schedule.space_approved.insert(sync_dir.id, *needed);
            Ok(())
        }
    };
    if let Err(err) = result {
        tracing::warn!("could not reschedule a dismissed item: {err}");
    }
    schedule.wake(sync_dir.id);
}

#[allow(clippy::too_many_arguments)]
fn activate_error(
    shared: &Shared,
    db: &DatabaseConnection,
    model: &mut Model,
    capabilities: &mut HashMap<String, Capabilities>,
    remote_name: &str,
    local: &str,
    remote_path: &str,
    id: u64,
) {
    let Some(stored) = model.error_by_id(remote_name, local, remote_path, id) else {
        return;
    };
    if let SyncError::Conflict {
        id: conflict_id,
        rel,
        kind,
        detail,
    } = &stored.error
    {
        // Bind a deletion to exactly what is shown now.
        let token = (kind == "edit_delete")
            .then(|| {
                let (remote, dir) = find_pair(db, remote_name, local, remote_path)?;
                let caps = caps_for(db, capabilities, &remote.name).ok()?;
                let pair = Pair {
                    db,
                    remote: &remote,
                    dir: &dir,
                    caps: &caps,
                };
                pass::item_token(&pair, rel).ok()
            })
            .flatten();
        shared.dialog(
            "conflict-info",
            model::conflict_title(kind, rel),
            json!({
                "remote": remote_name,
                "local": local,
                "remotePath": remote_path,
                "id": id,
                "conflictId": conflict_id,
                "text": model::conflict_summary(kind, detail),
                "canDelete": token.is_some(),
                "token": token.unwrap_or_default(),
            })
            .to_string(),
        );
        return;
    }
    if let SyncError::Space { needed, free } = &stored.error {
        shared.dialog(
            "confirm-space",
            tr::tr!("Not enough space on the remote"),
            json!({
                "remote": remote_name,
                "local": local,
                "remotePath": remote_path,
                "id": id,
                "text": model::space_text(*needed, *free),
            })
            .to_string(),
        );
        return;
    }
    let title = match &stored.error {
        SyncError::General(..) => tr::tr!("Would you like to dismiss this error?"),
        SyncError::Item { state, reason, .. } if state == store::RETRYING => tr::tr!(
            "{}\n\nThis item is retried automatically. Retry it now?",
            reason
        ),
        SyncError::Item { reason, .. } => tr::tr!(
            "{}\n\nNothing was changed. Check this item again now?",
            reason
        ),
        SyncError::Conflict { .. } | SyncError::Space { .. } => return,
    };
    shared.dialog(
        "confirm-dismiss",
        title,
        error_ref(remote_name, local, remote_path, id),
    );
}

fn error_ref(remote: &str, local: &str, remote_path: &str, id: u64) -> String {
    json!({
        "remote": remote,
        "local": local,
        "remotePath": remote_path,
        "id": id,
    })
    .to_string()
}

fn submit_login(shared: &Shared, db: &DatabaseConnection, model: &mut Model, req: LoginRequest) {
    shared.cancel_auth.store(false, Ordering::Relaxed);
    let label = req.kind_label();
    let result = login::create_remote(db, &req, &shared.cancel_auth, || {
        shared.dialog(
            "auth",
            tr::tr!("Authenticating to {}...", label),
            tr::tr!(
                "Follow the link that opened in your browser, and come back once you've finished."
            ),
        );
    });
    match result {
        Ok(remote) => {
            model.ensure_remote(&remote.name);
            shared.dialog("login-ok", "", remote.name);
        }
        Err(err) if err == "cancelled" => shared.dialog("auth-done", "", ""),
        Err(err) => {
            shared.dialog("auth-done", "", "");
            shared.dialog("error", tr::tr!("Unable to log in"), err);
        }
    }
}

fn add_dir(
    shared: &Shared,
    db: &DatabaseConnection,
    model: &mut Model,
    remote_name: &str,
    local_raw: &str,
    remote_raw: &str,
) {
    if !Path::new(local_raw).is_absolute() {
        shared.dialog(
            "error",
            tr::tr!("The specified local directory needs to be an absolute path"),
            "",
        );
        return;
    }
    let db_remote = match util::await_future(
        RemotesEntity::find()
            .filter(RemotesColumn::Name.eq(remote_name))
            .one(db),
    ) {
        Ok(Some(remote)) => remote,
        Ok(None) => {
            shared.dialog("error", tr::tr!("Unable to log in"), remote_name.to_owned());
            return;
        }
        Err(err) => {
            shared.dialog(
                "error",
                tr::tr!("Unable to read the synchronization settings"),
                err.to_string(),
            );
            return;
        }
    };
    let local_text = format!("/{}", util::strip_slashes(local_raw));
    let remote_text = util::strip_slashes(remote_raw);
    let local_path = Path::new(&local_text);
    match rclone::sync::stat(remote_name, &remote_text) {
        Ok(None) => {
            shared.dialog(
                "error",
                tr::tr!("The specified remote directory doesn't exist"),
                "",
            );
            return;
        }
        Err(err) => {
            shared.dialog(
                "error",
                tr::tr!("Failed to check if the specified remote directory exists"),
                err.error,
            );
            return;
        }
        Ok(Some(item)) if !item.is_dir => {
            shared.dialog("error", "The specified remote path is not a directory", "");
            return;
        }
        Ok(Some(_)) => {}
    }
    let existing = util::await_future(
        SyncDirsEntity::find()
            .filter(SyncDirsColumn::RemoteId.eq(db_remote.id))
            .filter(SyncDirsColumn::LocalPath.eq(local_text.clone()))
            .filter(SyncDirsColumn::RemotePath.eq(remote_text.clone()))
            .one(db),
    );
    match existing {
        Ok(Some(_)) => {
            shared.dialog(
                "error",
                tr::tr!("The specified directory pair is already being synced"),
                "",
            );
            return;
        }
        Ok(None) => {}
        Err(err) => {
            shared.dialog(
                "error",
                tr::tr!("Unable to read the synchronization settings"),
                err.to_string(),
            );
            return;
        }
    }
    if !local_path.exists() {
        shared.dialog(
            "error",
            tr::tr!("The specified local directory doesn't exist"),
            "",
        );
        return;
    }
    if !local_path.is_dir() {
        shared.dialog(
            "error",
            tr::tr!("The specified local path isn't a directory"),
            "",
        );
        return;
    }
    if !local_path.is_absolute() {
        shared.dialog(
            "error",
            tr::tr!("The specified local directory needs to be an absolute path"),
            "",
        );
        return;
    }
    if let Err(err) = super::exclusions::initialize(local_path) {
        shared.dialog("error", tr::tr!("File/Folder Exclusions"), err);
        return;
    }
    // A new pair starts paused so its exclusions can be edited before the
    // first pass transfers anything.
    let inserted: Result<(), DbErr> = util::await_future(async {
        let tx = db.begin().await?;
        let dir = SyncDirsActiveModel {
            remote_id: ActiveValue::Set(db_remote.id),
            local_path: ActiveValue::Set(local_text.clone()),
            remote_path: ActiveValue::Set(remote_text.clone()),
            ..Default::default()
        }
        .insert(&tx)
        .await?;
        tx.execute(Statement::from_sql_and_values(
            sea_orm::DbBackend::Sqlite,
            "UPDATE sync_dirs SET paused = 1 WHERE id = ?",
            vec![dir.id.into()],
        ))
        .await?;
        tx.commit().await
    });
    if inserted.is_err() {
        shared.dialog(
            "error",
            tr::tr!("Unable to connect to database [{}].", "insert"),
            "",
        );
        return;
    }
    model.ensure_dir(remote_name, &local_text, &remote_text);
    model.set_paused(remote_name, &local_text, &remote_text, true);
    shared.dialog(
        "dir-added",
        "",
        json!({ "local": local_text, "remotePath": remote_text }).to_string(),
    );
}

fn list_dir_names(remote: &str, path: &str) -> Result<Vec<String>, String> {
    let items = rclone::sync::list(remote, path, false, RcloneListFilter::Dirs)
        .map_err(|err| err.to_string())?;
    let mut names: Vec<String> = items.into_iter().map(|item| item.name).collect();
    names.sort_by_cached_key(|name| name.to_lowercase());
    Ok(names)
}

/// How long a missing local folder may take to appear before it is reported.
/// FUSE filesystems such as VerFSNext mount their folders after login, often
/// after Celestial has started.
#[cfg(not(test))]
const LOCAL_ROOT_GRACE: Duration = Duration::from_secs(120);
#[cfg(test)]
const LOCAL_ROOT_GRACE: Duration = Duration::ZERO;

/// When each pair's local folder was first found unavailable.
static LOCAL_ROOT_WAITS: std::sync::Mutex<Option<HashMap<i32, Instant>>> =
    std::sync::Mutex::new(None);

/// Whether the local folder can be synchronized. An empty folder for a pair
/// that has synchronized before is a mount point whose filesystem is not
/// mounted yet.
fn local_root_ready(db: &DatabaseConnection, sync_dir: &SyncDirsModel) -> Result<(), String> {
    let mut entries = fs::read_dir(&sync_dir.local_path).map_err(|err| err.to_string())?;
    if entries.next().is_none() && store::load_baselines(db, sync_dir).is_ok_and(|b| !b.is_empty())
    {
        return Err("the folder is empty; its drive may not be mounted yet".into());
    }
    Ok(())
}

/// Whether to keep waiting quietly for an unavailable local folder.
pub(super) fn waiting_for_local_root(id: i32, grace: Duration) -> bool {
    let mut waits = LOCAL_ROOT_WAITS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let since = *waits
        .get_or_insert_with(HashMap::new)
        .entry(id)
        .or_insert_with(Instant::now);
    since.elapsed() < grace
}

pub(super) fn local_root_returned(id: i32) {
    let mut waits = LOCAL_ROOT_WAITS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if let Some(waits) = waits.as_mut() {
        waits.remove(&id);
    }
}

/// Why a pair's folders cannot be used now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unavailable {
    /// Already shown to the person.
    Shown,
    /// The provider refuses requests for now.
    Refused,
}

/// Check that both folders of a pair are there. Returns the identity of the
/// remote folder, when the provider has one. `remote_known` skips asking for
/// the remote folder: its last listing is known to be current.
pub(super) fn pair_roots(
    db: &DatabaseConnection,
    remote: &RemotesModel,
    sync_dir: &SyncDirsModel,
    model: &mut Model,
    shared: &Shared,
    remote_known: bool,
) -> Result<Option<String>, Unavailable> {
    if !matches!(sync_dir.exists(db), Ok(true)) {
        return Err(Unavailable::Shown);
    }
    if let Err(err) = local_root_ready(db, sync_dir) {
        if waiting_for_local_root(sync_dir.id, LOCAL_ROOT_GRACE) {
            model.set_status(
                &remote.name,
                &sync_dir.local_path,
                &sync_dir.remote_path,
                tr::tr!("Waiting for the local folder to become available..."),
            );
            shared.publish(model);
            return Err(Unavailable::Shown);
        }
        pair_error(
            model,
            shared,
            &remote.name,
            sync_dir,
            Some(SyncError::General(
                sync_dir.local_path.clone(),
                format!("Local sync folder is unavailable: {err}"),
            )),
        );
        return Err(Unavailable::Shown);
    }
    local_root_returned(sync_dir.id);
    if remote_known {
        return Ok(None);
    }
    match rclone::sync::stat(&remote.name, &sync_dir.remote_path) {
        Ok(Some(item)) if item.is_dir => Ok(item.id),
        Err(err) if rclone::is_rate_limited(&err.error) => Err(Unavailable::Refused),
        result => {
            let message = match result {
                Err(err) => err.error,
                _ => "Remote sync folder is unavailable; automatic deletion is paused".into(),
            };
            pair_error(
                model,
                shared,
                &remote.name,
                sync_dir,
                Some(SyncError::General(sync_dir.remote_path.clone(), message)),
            );
            Err(Unavailable::Shown)
        }
    }
}

/// How often a pair with no local changes asks what changed on its remote, or
/// lists its remote folder where the provider cannot tell. Local changes are
/// still picked up on the next pass.
const REMOTE_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// The longest a pair may wait between passes, whatever it asks for, so its
/// schedule cannot overflow and a folder cannot be forgotten for good.
pub const MAX_SYNC_INTERVAL: Duration = Duration::from_secs(30 * 24 * 3600);

/// When each pair's remote folder was last checked, and how long to wait
/// before the next check.
#[derive(Default)]
struct RemoteChecks(HashMap<i32, (Instant, Duration)>);

impl RemoteChecks {
    fn due(&self, id: i32) -> bool {
        self.0
            .get(&id)
            .is_none_or(|(at, interval)| at.elapsed() >= *interval)
    }

    fn done(&mut self, id: i32) {
        self.0.insert(id, (Instant::now(), REMOTE_CHECK_INTERVAL));
    }

    /// A pass took `took`: a slow remote is checked less often instead of
    /// overrunning its schedule.
    fn done_after(&mut self, id: i32, took: Duration) {
        let interval = REMOTE_CHECK_INTERVAL.max(took.saturating_mul(2));
        if interval > REMOTE_CHECK_INTERVAL {
            tracing::info!(
                pair = id,
                ?took,
                ?interval,
                "slow pass; checking the remote less often"
            );
        }
        self.0.insert(id, (Instant::now(), interval));
    }

    fn forget(&mut self, id: i32) {
        self.0.remove(&id);
    }
}

trait KindLabel {
    fn kind_label(&self) -> String;
}

impl KindLabel for LoginRequest {
    fn kind_label(&self) -> String {
        match self.kind.as_str() {
            "dropbox" => "Dropbox",
            "gdrive" => "Google Drive",
            "pcloud" => "pCloud",
            "nextcloud" => "Nextcloud",
            "owncloud" => "Owncloud",
            "protondrive" => "Proton Drive",
            "webdav" => "WebDAV",
            other => other,
        }
        .to_owned()
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
