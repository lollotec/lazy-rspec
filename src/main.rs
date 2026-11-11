mod launch;
mod paths;
mod seccomp;
mod state;
mod statcache;
mod tracer;

use std::ffi::OsString;
use std::io::BufWriter;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};

const USAGE: &str = "\
Usage: lazy-rspec trace [options] -- COMMAND [ARGS...]

Run COMMAND, record every project file it consults, and write the state
hash of each one to a trace report.

Options:
  --root DIR            Project root (default: current directory)
  --out FILE            Trace report (default: ROOT/.lazy-rspec/last-trace)
  --ignore PATH         Project-relative path to leave untracked; repeatable
  --no-default-ignores  Do not ignore tmp, log, coverage, .lazy-rspec, .git
  --stats               Print counters to stderr when done
";

struct Options {
    root: PathBuf,
    out: Option<PathBuf>,
    ignores: Vec<Vec<u8>>,
    default_ignores: bool,
    stats: bool,
    command: Vec<OsString>,
}

fn parse_args() -> Result<Options, String> {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_ref().and_then(|a| a.to_str()) {
        Some("trace") => {}
        Some("-h") | Some("--help") | Some("help") => {
            print!("{USAGE}");
            std::process::exit(0);
        }
        _ => return Err("expected the `trace` subcommand".into()),
    }
    let mut o = Options {
        root: PathBuf::from("."),
        out: None,
        ignores: Vec::new(),
        default_ignores: true,
        stats: false,
        command: Vec::new(),
    };
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match a.to_str() {
            Some("--") => {
                o.command = args.collect();
                break;
            }
            Some("--root") => o.root = value("--root")?.into(),
            Some("--out") => o.out = Some(value("--out")?.into()),
            Some("--ignore") => {
                let v = value("--ignore")?.into_vec();
                let trimmed = v.strip_suffix(b"/").unwrap_or(&v);
                o.ignores.push(trimmed.strip_prefix(b"./").unwrap_or(trimmed).to_vec());
            }
            Some("--no-default-ignores") => o.default_ignores = false,
            Some("--stats") => o.stats = true,
            _ => return Err(format!("unknown option {}", a.to_string_lossy())),
        }
    }
    if o.command.is_empty() {
        return Err("no command given after `--`".into());
    }
    if o.default_ignores {
        o.ignores.extend(paths::DEFAULT_IGNORES.iter().map(|s| s.as_bytes().to_vec()));
    }
    Ok(o)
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

fn run() -> Result<i32, String> {
    let opts = parse_args().map_err(|e| format!("{e}\n\n{USAGE}"))?;
    let policy = paths::Policy::new(&opts.root, opts.ignores)
        .map_err(|e| format!("cannot use root {}: {e}", opts.root.display()))?;
    let state_dir = prepare_state_dir(&policy.root)
        .map_err(|e| format!("cannot create {}/.lazy-rspec: {e}", policy.root.display()))?;
    let out_path = opts.out.unwrap_or_else(|| state_dir.join("last-trace"));
    let out = std::fs::File::create(&out_path)
        .map_err(|e| format!("cannot write {}: {e}", out_path.display()))?;
    let cache_path = state_dir.join("statcache");
    let mut cache = statcache::StatCache::load(&cache_path);

    let started = std::time::Instant::now();
    let child = launch::spawn(&opts.command).map_err(|e| e.to_string())?;
    CHILD.store(child.pid, Ordering::Relaxed);
    install_signals();

    let status: std::cell::Cell<Option<i32>> = std::cell::Cell::new(None);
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

    let mut tracer =
        tracer::Tracer::new(child.listener.as_raw_fd(), &policy, &mut cache, BufWriter::new(out));
    let traced = tracer.run(|| reap(false));
    let stats = std::mem::take(&mut tracer.stats);
    drop(tracer);
    while status.get().is_none() {
        reap(true);
    }
    traced.map_err(|e| format!("tracing failed: {e}"))?;

    if let Err(e) = cache.save(&cache_path) {
        eprintln!("lazy-rspec: warning: cannot save stat cache: {e}");
    }
    if stats.unreadable > 0 {
        eprintln!(
            "lazy-rspec: warning: {} file accesses could not be resolved; the trace may be incomplete",
            stats.unreadable
        );
    }
    if opts.stats {
        eprintln!(
            "lazy-rspec: {} notifications, {} recorded, {} outside root, {} ignored, \
             {} after prelude, {} unresolved; {} files hashed, {} from stat cache; {:.3}s",
            stats.notifications,
            stats.recorded,
            stats.outside_root,
            stats.ignored,
            stats.after_prelude,
            stats.unreadable,
            cache.misses,
            cache.hits,
            started.elapsed().as_secs_f64()
        );
    }

    let st = status.get().unwrap_or(0);
    Ok(if libc::WIFSIGNALED(st) { 128 + libc::WTERMSIG(st) } else { libc::WEXITSTATUS(st) })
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
