mod launch;
mod maintain;
mod paths;
mod record;
mod report;
mod run;
mod s3;
mod seccomp;
mod statcache;
mod state;
mod store;
mod sync;
#[cfg(test)]
mod testing;
mod tracer;

use std::cell::Cell;
use std::ffi::OsString;
use std::io::BufWriter;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};

const USAGE: &str = "\
Usage: lazy-rspec run [options] [-- RSPEC_ARGS...]
       lazy-rspec trace [options] -- COMMAND [ARGS...]
       lazy-rspec cache merge [--root DIR] STORE...
       lazy-rspec cache push [--root DIR] S3_URL
       lazy-rspec cache prune [--root DIR] [--keep-days N]
       lazy-rspec cache stats [--root DIR]

run    Run the project's specs, skipping every spec file whose recorded
       inputs are unchanged and replaying its cached result instead.
trace  Run COMMAND and write the state hash of every project file it
       consulted to a report.
cache  Maintain the result cache in ROOT/.lazy-rspec/store. `merge` copies in
       the records of other stores: directories, for example from parallel
       CI jobs, or s3://bucket/prefix URLs. `push` copies every local record
       to an S3 store.
       `prune` removes traces unused for N days (default 30). `run` prunes
       with the default once a day.

Options for both:
  --root DIR            Project root (default: current directory)
  --ignore PATH         Project-relative path to leave untracked; repeatable
  --no-default-ignores  Do not ignore tmp, log, coverage, .lazy-rspec, .git
  --autoload-dir PATH   Directory whose listing is not tracked because an
                        autoloader scans it; repeatable (default: app and lib
                        when the project has config/application.rb)
  --no-autoload-dirs    Track every directory listing
  --stats               Print counters to stderr when done

Options for run:
  --runner COMMAND      Command that starts the fork server, split on spaces.
                        Not needed when started through the gem's
                        `lazy-rspec` executable. (Default otherwise:
                        $LAZY_RSPEC_RUNNER, else lazy-rspec-runner, through
                        `bundle exec` when the project has a Gemfile)
  --global-file PATH    File whose contents are an input to every spec even
                        if no spec reads it; repeatable (Gemfile.lock is
                        always included)
  --global-env NAME     Environment variable whose value is an input to
                        every spec; repeatable
  --remote S3_URL       Share results through s3://bucket/prefix: fetch the
                        traces for the selected spec files before deciding
                        what to run, and upload new ones afterwards.
                        (Default: $LAZY_RSPEC_REMOTE.) Credentials, region
                        and endpoint come from the usual AWS_* variables

Options for trace:
  --out FILE            Trace report (default: ROOT/.lazy-rspec/last-trace)
";

#[derive(PartialEq)]
enum Command {
    Run,
    Trace,
}

struct Options {
    command: Command,
    root: PathBuf,
    out: Option<PathBuf>,
    ignores: Vec<Vec<u8>>,
    default_ignores: bool,
    autoload_dirs: Vec<Vec<u8>>,
    default_autoload_dirs: bool,
    stats: bool,
    runner: Option<String>,
    remote: Option<String>,
    global_files: Vec<String>,
    global_envs: Vec<String>,
    args: Vec<OsString>,
}

fn parse_args() -> Result<Options, String> {
    let mut args = std::env::args_os().skip(1);
    let command = match args.next().as_ref().and_then(|a| a.to_str()) {
        Some("run") => Command::Run,
        Some("trace") => Command::Trace,
        Some("-h") | Some("--help") | Some("help") => {
            print!("{USAGE}");
            std::process::exit(0);
        }
        _ => return Err("expected `run`, `trace` or `cache`".into()),
    };
    let mut o = Options {
        command,
        root: PathBuf::from("."),
        out: None,
        ignores: Vec::new(),
        default_ignores: true,
        autoload_dirs: Vec::new(),
        default_autoload_dirs: true,
        stats: false,
        runner: None,
        remote: std::env::var("LAZY_RSPEC_REMOTE").ok().filter(|v| !v.is_empty()),
        global_files: vec!["Gemfile.lock".into()],
        global_envs: Vec::new(),
        args: Vec::new(),
    };
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        let mut text =
            |name: &str| value(name)?.into_string().map_err(|_| format!("{name} must be valid UTF-8"));
        let run_only = |name: &str| {
            if o.command == Command::Run {
                Ok(())
            } else {
                Err(format!("{name} only applies to `run`"))
            }
        };
        match a.to_str() {
            Some("--") => {
                o.args = args.collect();
                break;
            }
            Some("--root") => o.root = text("--root")?.into(),
            Some("--out") if o.command == Command::Trace => o.out = Some(text("--out")?.into()),
            Some("--ignore") => o.ignores.push(relative_arg(text("--ignore")?)),
            Some("--autoload-dir") => o.autoload_dirs.push(relative_arg(text("--autoload-dir")?)),
            Some("--no-autoload-dirs") => o.default_autoload_dirs = false,
            Some("--no-default-ignores") => o.default_ignores = false,
            Some("--stats") => o.stats = true,
            Some("--runner") => {
                run_only("--runner")?;
                o.runner = Some(text("--runner")?);
            }
            Some("--remote") => {
                run_only("--remote")?;
                o.remote = Some(text("--remote")?);
            }
            Some("--global-file") => {
                run_only("--global-file")?;
                o.global_files.push(text("--global-file")?);
            }
            Some("--global-env") => {
                run_only("--global-env")?;
                o.global_envs.push(text("--global-env")?);
            }
            _ => return Err(format!("unknown option {}", a.to_string_lossy())),
        }
    }
    if o.command == Command::Trace && o.args.is_empty() {
        return Err("no command given after `--`".into());
    }
    if o.default_ignores {
        o.ignores.extend(paths::DEFAULT_IGNORES.iter().map(|s| s.as_bytes().to_vec()));
    }
    Ok(o)
}

/// A project-relative path option without `./` or a trailing slash.
fn relative_arg(value: String) -> Vec<u8> {
    let v = value.into_bytes();
    let trimmed = v.strip_suffix(b"/").unwrap_or(&v);
    trimmed.strip_prefix(b"./").unwrap_or(trimmed).to_vec()
}

static CHILD: AtomicI32 = AtomicI32::new(0);

extern "C" fn wake(_: libc::c_int) {}

extern "C" fn forward(sig: libc::c_int) {
    let pid = CHILD.load(Ordering::Relaxed);
    if pid > 0 {
        // SAFETY: kill is async-signal-safe.
        unsafe { libc::kill(pid, sig) };
    }
}

fn install_signals() {
    // SAFETY: the handlers only call async-signal-safe functions.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(&mut sa.sa_mask);
        // No SA_RESTART: the tick must interrupt a blocked poll or ioctl so
        // the loop can reap the child and notice that tracing has ended.
        sa.sa_sigaction = wake as extern "C" fn(libc::c_int) as usize;
        libc::sigaction(libc::SIGALRM, &sa, std::ptr::null_mut());
        sa.sa_sigaction = forward as extern "C" fn(libc::c_int) as usize;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGHUP, &sa, std::ptr::null_mut());
        // The terminal delivers these to the whole foreground group. The
        // supervisor must outlive the command, or its syscalls start failing.
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);

        let tick = libc::timeval { tv_sec: 0, tv_usec: 100_000 };
        let timer = libc::itimerval { it_interval: tick, it_value: tick };
        libc::setitimer(libc::ITIMER_REAL, &timer, std::ptr::null_mut());
    }
}

fn prepare_state_dir(root: &Path) -> std::io::Result<PathBuf> {
    let dir = root.join(".lazy-rspec");
    if !dir.exists() {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(".gitignore"), "*\n")?;
    }
    Ok(dir)
}

/// Run `command` under the tracer until it and all its descendants exit.
/// Returns the command's exit status, the tracer's counters and the sink.
fn supervise<S: tracer::Sink>(
    command: &[OsString],
    policy: &paths::Policy,
    cache: &mut statcache::StatCache,
    sink: S,
) -> Result<(i32, tracer::Stats, S), String> {
    let child = launch::spawn(command).map_err(|e| e.to_string())?;
    if std::env::var_os("LAZY_RSPEC_NO_SYNC_WAKEUP").is_none() {
        seccomp::enable_sync_wakeup(child.listener.as_raw_fd());
    }
    CHILD.store(child.pid, Ordering::Relaxed);
    install_signals();

    let status: Cell<Option<i32>> = Cell::new(None);
    let reap = |block: bool| {
        if status.get().is_some() {
            return;
        }
        let mut st = 0;
        // SAFETY: waiting on our own child.
        let r = unsafe { libc::waitpid(child.pid, &mut st, if block { 0 } else { libc::WNOHANG }) };
        if r == child.pid {
            status.set(Some(st));
        }
    };

    let mut tracer = tracer::Tracer::new(child.listener.as_raw_fd(), policy, cache, sink);
    let traced = tracer.run(|| {
        reap(false);
        status.get().is_some()
    });
    let tracer::Tracer { sink, stats, sink_error, .. } = tracer;
    if traced.is_err() {
        // The supervisor has stopped answering, and every traced process is
        // blocked on it or soon will be. Waiting for the command to finish
        // would wait for ever, so end it.
        // SAFETY: signalling our own child.
        unsafe { libc::kill(child.pid, libc::SIGKILL) };
    }
    // Closing the listener makes any syscall still waiting on it fail
    // instead of block.
    drop(child.listener);
    while status.get().is_none() {
        reap(true);
    }
    traced.map_err(|e| format!("tracing failed: {e}"))?;
    if let Some(e) = sink_error {
        eprintln!("lazy-rspec: warning: recording this run failed part-way: {e}");
    }

    if stats.false_hangups > 0 {
        record_event(&format!(
            "the kernel signalled the end of tracing while the command was still running \
             ({} time(s), poll events {:#x}); carried on",
            stats.false_hangups, stats.false_hangup_events
        ));
    }
    if stats.unreadable > 0 {
        eprintln!(
            "lazy-rspec: warning: {} file accesses could not be resolved; the trace is incomplete",
            stats.unreadable
        );
    }
    let st = status.get().unwrap_or(0);
    let code = if libc::WIFSIGNALED(st) { 128 + libc::WTERMSIG(st) } else { libc::WEXITSTATUS(st) };
    Ok((code, stats, sink))
}

/// Append a line to the file named by `LAZY_RSPEC_EVENT_LOG`, if set. For
/// rare conditions that were handled but are worth knowing about, such as
/// when hunting a problem that only shows up in CI.
fn record_event(message: &str) {
    use std::io::Write;
    let Some(path) = std::env::var_os("LAZY_RSPEC_EVENT_LOG").filter(|p| !p.is_empty()) else { return };
    if let Ok(mut file) = std::fs::File::options().create(true).append(true).open(path) {
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
        let _ = writeln!(file, "pid {} kernel {}: {message}", std::process::id(), kernel.trim());
    }
}

fn print_stats(stats: &tracer::Stats, cache: &statcache::StatCache, started: std::time::Instant) {
    eprintln!(
        "lazy-rspec: {} notifications, {} recorded, {} outside root, {} ignored, \
         {} unrecorded root, {} unresolved; {} files hashed, {} from stat cache; {:.3}s",
        stats.notifications,
        stats.recorded,
        stats.outside_root,
        stats.ignored,
        stats.root_unrecorded,
        stats.unreadable,
        cache.misses,
        cache.hits,
        started.elapsed().as_secs_f64()
    );
}

fn runner_command(opts: &Options, root: &Path) -> Vec<OsString> {
    // The gem's launcher passes the command one argument per line, so that
    // paths containing spaces survive.
    if opts.runner.is_none() {
        if let Some(argv) = std::env::var_os("LAZY_RSPEC_RUNNER_ARGV") {
            let parts: Vec<OsString> = argv
                .into_vec()
                .split(|&b| b == b'\n')
                .filter(|part| !part.is_empty())
                .map(|part| OsString::from_vec(part.to_vec()))
                .collect();
            if !parts.is_empty() {
                return parts;
            }
        }
    }
    let configured = opts.runner.clone().or_else(|| std::env::var("LAZY_RSPEC_RUNNER").ok());
    match configured {
        Some(cmd) => cmd.split_whitespace().map(OsString::from).collect(),
        None if root.join("Gemfile").exists() => {
            ["bundle", "exec", "lazy-rspec-runner"].map(OsString::from).to_vec()
        }
        None => vec!["lazy-rspec-runner".into()],
    }
}

/// Inputs that are not traced per path, as name and value pairs.
fn global_inputs(opts: &Options, root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut inputs = Vec::new();
    for file in &opts.global_files {
        let value = match statcache::hash_file(&root.join(file)) {
            Ok(hash) => hash.to_vec(),
            Err(_) => b"absent".to_vec(),
        };
        inputs.push((format!("file:{file}"), value));
    }
    for name in &opts.global_envs {
        let value = std::env::var_os(name).map(|v| v.into_vec()).unwrap_or_default();
        inputs.push((format!("env:{name}"), value));
    }
    inputs
}

/// Delete run directories left behind by supervisors that no longer exist.
fn remove_stale_run_dirs(state_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(state_dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid = name.to_str().and_then(|n| n.strip_prefix("run-")).and_then(|p| p.parse::<u32>().ok());
        if let Some(pid) = pid {
            if !Path::new(&format!("/proc/{pid}")).exists() {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

fn print_summary(s: &run::Summary) {
    if !s.planned {
        return;
    }
    let mut line = format!(
        "lazy-rspec: {} spec file{}: {} unchanged and replayed from cache, {} run",
        s.files,
        if s.files == 1 { "" } else { "s" },
        s.hits,
        s.ran
    );
    if let Some(reason) = &s.uncacheable {
        line.push_str(&format!(" (caching is off for this run: {reason})"));
    } else if s.unstable > 0 {
        line.push_str(&format!(
            " ({} not cached because an input changed while it ran, for example {})",
            s.unstable,
            s.unstable_example.as_deref().unwrap_or("?")
        ));
    }
    eprintln!("{line}");
}

const DEFAULT_KEEP_DAYS: u64 = 30;
const DAY: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

fn cache_command(args: &[String]) -> Result<i32, String> {
    let usage = || format!("unrecognised cache command\n\n{USAGE}");
    let (action, mut rest) = args.split_first().ok_or_else(usage)?;
    let mut root = PathBuf::from(".");
    let mut keep_days = DEFAULT_KEEP_DAYS;
    let mut sources: Vec<String> = Vec::new();
    while let Some((arg, tail)) = rest.split_first() {
        rest = tail;
        let mut value = |name: &str| {
            let (v, tail) = rest.split_first().ok_or(format!("{name} needs a value"))?;
            rest = tail;
            Ok::<_, String>(v.clone())
        };
        match arg.as_str() {
            "--root" => root = value("--root")?.into(),
            "--keep-days" if action == "prune" => {
                keep_days = value("--keep-days")?.parse().map_err(|_| "--keep-days needs a number")?;
            }
            a if (action == "merge" || action == "push") && !a.starts_with("--") => {
                sources.push(a.to_string())
            }
            _ => return Err(usage()),
        }
    }
    let state_dir = prepare_state_dir(&root).map_err(|e| format!("cannot use {}: {e}", root.display()))?;
    let store = store::FsStore::new(&state_dir.join("store"));
    let failed = |e: std::io::Error| format!("cache {action} failed: {e}");
    match action.as_str() {
        "merge" if !sources.is_empty() => {
            for source in &sources {
                let r = if s3::is_s3_url(source) {
                    maintain::merge(&store, &s3::S3Store::open(source)?).map_err(failed)?
                } else if Path::new(source).is_dir() {
                    maintain::merge(&store, &store::FsStore::new(Path::new(source))).map_err(failed)?
                } else {
                    return Err(format!("{source} is neither a directory nor an s3:// URL"));
                };
                println!(
                    "{source}: {} added, {} already present, {} rejected",
                    r.added, r.already_present, r.rejected
                );
            }
        }
        "push" if sources.len() == 1 && s3::is_s3_url(&sources[0]) => {
            let r = maintain::merge(&s3::S3Store::open(&sources[0])?, &store).map_err(failed)?;
            println!(
                "{}: {} added, {} already present, {} rejected",
                sources[0], r.added, r.already_present, r.rejected
            );
        }
        "prune" => {
            let now = std::time::SystemTime::now();
            let r = maintain::prune(&store, DAY * keep_days as u32, now).map_err(failed)?;
            println!(
                "removed {} traces and {} prelude sets; kept {} and {}",
                r.traces_removed, r.sets_removed, r.traces_kept, r.sets_kept
            );
        }
        "stats" => {
            let s = maintain::stats(&store).map_err(failed)?;
            println!("{} traces for {} spec keys, {} prelude sets", s.traces, s.spec_keys, s.sets);
        }
        _ => return Err(usage()),
    }
    Ok(0)
}

/// Prune with the defaults if a day has passed since the last time.
fn prune_daily(state_dir: &Path, store: &dyn store::Store) {
    let marker = state_dir.join("last-prune");
    let now = std::time::SystemTime::now();
    let last = std::fs::metadata(&marker).and_then(|m| m.modified()).ok();
    let due = last.is_some_and(|t| now.duration_since(t).is_ok_and(|d| d >= DAY));
    if due {
        let _ = maintain::prune(store, DAY * DEFAULT_KEEP_DAYS as u32, now);
    }
    if due || last.is_none() {
        let _ = std::fs::write(&marker, "");
    }
}

fn print_sync_report(url: &str, r: &sync::SyncReport) {
    eprintln!("lazy-rspec: {url}: {} fetched, {} uploaded, {} refreshed", r.fetched, r.pushed, r.refreshed);
    if let Some(error) = &r.error {
        eprintln!("lazy-rspec: warning: the remote cache was not fully used: {error}");
    }
}

fn run() -> Result<i32, String> {
    let argv: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    if argv.first().map(String::as_str) == Some("cache") {
        return cache_command(&argv[1..]);
    }
    let opts = parse_args().map_err(|e| format!("{e}\n\n{USAGE}"))?;
    let mut autoload_dirs = opts.autoload_dirs.clone();
    if !opts.default_autoload_dirs {
        autoload_dirs.clear();
    } else if autoload_dirs.is_empty() && opts.root.join("config/application.rb").exists() {
        autoload_dirs = vec![b"app".to_vec(), b"lib".to_vec()];
    }
    let policy = paths::Policy::new(&opts.root, opts.ignores.clone(), autoload_dirs)
        .map_err(|e| format!("cannot use root {}: {e}", opts.root.display()))?;
    let state_dir = prepare_state_dir(&policy.root)
        .map_err(|e| format!("cannot create {}/.lazy-rspec: {e}", policy.root.display()))?;
    let cache_path = state_dir.join("statcache");
    let mut cache = statcache::StatCache::load(&cache_path);
    let started = std::time::Instant::now();

    let (code, stats) = match opts.command {
        Command::Trace => {
            let out_path = opts.out.clone().unwrap_or_else(|| state_dir.join("last-trace"));
            let out = std::fs::File::create(&out_path)
                .map_err(|e| format!("cannot write {}: {e}", out_path.display()))?;
            let sink = report::ReportSink::new(BufWriter::new(out)).map_err(|e| e.to_string())?;
            let (code, stats, sink) = supervise(&opts.args, &policy, &mut cache, sink)?;
            sink.finish().map_err(|e| format!("cannot write {}: {e}", out_path.display()))?;
            (code, stats)
        }
        Command::Run => {
            // Spec file labels are relative to the root, so run from it.
            std::env::set_current_dir(&policy.root)
                .map_err(|e| format!("cannot enter {}: {e}", policy.root.display()))?;
            remove_stale_run_dirs(&state_dir);
            let run_dir = state_dir.join(format!("run-{}", std::process::id()));
            std::fs::create_dir_all(&run_dir)
                .map_err(|e| format!("cannot create {}: {e}", run_dir.display()))?;
            std::env::set_var("LAZY_RSPEC_RUN_DIR", &run_dir);
            // bootsnap would serve cached load-path lookups and compiled
            // code, hiding file accesses from the tracer.
            std::env::set_var("DISABLE_BOOTSNAP", "1");

            let store = store::FsStore::new(&state_dir.join("store"));
            // Built before the command is forked, while this process is
            // still single-threaded.
            let remote = match &opts.remote {
                Some(url) => {
                    Some(s3::S3Store::open(url).map_err(|e| format!("cannot use --remote {url}: {e}"))?)
                }
                None => None,
            };
            let synced = remote.as_ref().map(|remote| sync::Synced::new(&store, remote));
            let active: &dyn store::Store = match &synced {
                Some(synced) => synced,
                None => &store,
            };
            let sink = run::RunSink::new(active, run_dir.clone(), global_inputs(&opts, &policy.root));
            let mut command = runner_command(&opts, &policy.root);
            command.extend(opts.args.iter().cloned());
            let outcome = supervise(&command, &policy, &mut cache, sink);
            let _ = std::fs::remove_dir_all(&run_dir);
            // Upload even if tracing failed part-way: what was stored is good.
            let summary = outcome.as_ref().ok().map(|(_, _, sink)| sink.summary.planned);
            let synced_report = synced.as_ref().map(|synced| synced.finish());
            let (code, stats, sink) = outcome?;
            print_summary(&sink.summary);
            if let (Some(report), Some(true)) = (&synced_report, summary) {
                print_sync_report(opts.remote.as_deref().unwrap_or(""), report);
            }
            prune_daily(&state_dir, &store);
            (code, stats)
        }
    };

    if let Err(e) = cache.save(&cache_path) {
        eprintln!("lazy-rspec: warning: cannot save stat cache: {e}");
    }
    if opts.stats {
        print_stats(&stats, &cache, started);
    }
    Ok(code)
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("lazy-rspec: {e}");
            std::process::exit(125);
        }
    }
}
