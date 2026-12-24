//! The `open(2)` flags the tool passes through `OpenOptionsExt::custom_flags` when it
//! reads or writes a file that someone else may have replaced: `O_NONBLOCK`, so that a
//! FIFO put in place of a file does not block the open, and `O_NOFOLLOW`, so that a
//! symlink is refused in the same call that opens the file. Directory-relative opens
//! also use `O_DIRECTORY` for each directory and `O_CLOEXEC` for each descriptor.
//!
//! The crate does not depend on `libc`, so the values are written out here, once, for
//! every target the tool can be built for. They are looked up by the target's
//! `std::env::consts::OS` and `ARCH` in one table ([`TABLE`]); a target that is not in it
//! gets `0` for each flag, and each caller then falls back to a check before the open (see
//! the callers). The test `every_linux_and_android_target_has_flags` compares the table
//! with the target list of the installed `rustc`, so an architecture that is added to
//! Rust shows up there instead of as a silent `0`.

/// The flags of one target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flags {
    pub nonblock: i32,
    pub nofollow: i32,
    pub directory: i32,
    pub cloexec: i32,
}

/// The value most Linux architectures share (the kernel's `asm-generic/fcntl.h`).
const LINUX_GENERIC: Flags = Flags {
    nonblock: 0o4000,
    nofollow: 0o400000,
    directory: 0x10000,
    cloexec: 0x80000,
};
/// Linux architectures that put `O_DIRECTORY` and `O_NOFOLLOW` lower.
const LINUX_LOW_NOFOLLOW: Flags = Flags {
    nonblock: 0o4000,
    nofollow: 0o100000,
    directory: 0x4000,
    ..LINUX_GENERIC
};
const LINUX_MIPS: Flags = Flags {
    nonblock: 0x80,
    nofollow: 0x20000,
    ..LINUX_GENERIC
};
const LINUX_SPARC: Flags = Flags {
    nonblock: 0x4000,
    nofollow: 0x20000,
    cloexec: 0x400000,
    ..LINUX_GENERIC
};
const fn bsd(directory: i32, cloexec: i32) -> Flags {
    Flags {
        nonblock: 0x4,
        nofollow: 0x100,
        directory,
        cloexec,
    }
}
const APPLE: Flags = bsd(0x100000, 0x1000000);
const SOLARIS: Flags = Flags {
    nonblock: 0x80,
    nofollow: 0x20000,
    directory: 0x1000000,
    cloexec: 0x800000,
};

/// `(os, arch, flags)`, where `os` and `arch` are values of `std::env::consts::OS` and
/// `ARCH` and an `arch` of `"*"` stands for every architecture of that system. The
/// values are those of `libc` 0.2.191 (glibc and musl agree on them).
pub const TABLE: &[(&str, &str, Flags)] = &[
    ("macos", "*", APPLE),
    ("ios", "*", APPLE),
    ("tvos", "*", APPLE),
    ("watchos", "*", APPLE),
    ("visionos", "*", APPLE),
    ("freebsd", "*", bsd(0x20000, 0x100000)),
    ("netbsd", "*", bsd(0x200000, 0x400000)),
    ("openbsd", "*", bsd(0x20000, 0x10000)),
    ("dragonfly", "*", bsd(0x8000000, 0x20000)),
    ("solaris", "*", SOLARIS),
    ("illumos", "*", SOLARIS),
    ("linux", "x86", LINUX_GENERIC),
    ("linux", "x86_64", LINUX_GENERIC),
    ("linux", "riscv32", LINUX_GENERIC),
    ("linux", "riscv64", LINUX_GENERIC),
    ("linux", "loongarch32", LINUX_GENERIC),
    ("linux", "loongarch64", LINUX_GENERIC),
    ("linux", "s390x", LINUX_GENERIC),
    ("linux", "hexagon", LINUX_GENERIC),
    ("linux", "csky", LINUX_GENERIC),
    ("linux", "wasm32", LINUX_GENERIC),
    ("linux", "arm", LINUX_LOW_NOFOLLOW),
    ("linux", "aarch64", LINUX_LOW_NOFOLLOW),
    ("linux", "m68k", LINUX_LOW_NOFOLLOW),
    ("linux", "powerpc", LINUX_LOW_NOFOLLOW),
    ("linux", "powerpc64", LINUX_LOW_NOFOLLOW),
    ("linux", "mips", LINUX_MIPS),
    ("linux", "mips64", LINUX_MIPS),
    ("linux", "mips32r6", LINUX_MIPS),
    ("linux", "mips64r6", LINUX_MIPS),
    ("linux", "sparc", LINUX_SPARC),
    ("linux", "sparc64", LINUX_SPARC),
    ("android", "x86", LINUX_GENERIC),
    ("android", "x86_64", LINUX_GENERIC),
    ("android", "riscv64", LINUX_GENERIC),
    ("android", "arm", LINUX_LOW_NOFOLLOW),
    ("android", "aarch64", LINUX_LOW_NOFOLLOW),
];

const fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// The flags of the target `os`/`arch`, if the table has them.
pub const fn lookup(os: &str, arch: &str) -> Option<Flags> {
    let mut i = 0;
    while i < TABLE.len() {
        let (row_os, row_arch, flags) = TABLE[i];
        if same(row_os, os) && (same(row_arch, "*") || same(row_arch, arch)) {
            return Some(flags);
        }
        i += 1;
    }
    None
}

/// The flags of the target this is built for, if known.
pub const HOST: Option<Flags> = lookup(std::env::consts::OS, std::env::consts::ARCH);

/// `O_NONBLOCK` of this target, or `0` where it is not known.
pub const O_NONBLOCK: i32 = match HOST {
    Some(flags) => flags.nonblock,
    None => 0,
};

/// `O_NOFOLLOW` of this target, or `0` where it is not known.
pub const O_NOFOLLOW: i32 = match HOST {
    Some(flags) => flags.nofollow,
    None => 0,
};

pub const O_DIRECTORY: i32 = match HOST {
    Some(flags) => flags.directory,
    None => 0,
};

pub const O_CLOEXEC: i32 = match HOST {
    Some(flags) => flags.cloexec,
    None => 0,
};

#[cfg(unix)]
pub(crate) fn effective_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid takes no arguments and always succeeds.
    unsafe { geteuid() }
}

// Each flag has a bit of its own: a typo in the table that
// merged them or set two bits would not compile.
const _: () = {
    let mut i = 0;
    while i < TABLE.len() {
        let flags = TABLE[i].2;
        assert!(flags.nonblock > 0 && flags.nonblock.count_ones() == 1);
        assert!(flags.nofollow > 0 && flags.nofollow.count_ones() == 1);
        assert!(flags.directory.count_ones() == 1 && flags.cloexec.count_ones() == 1);
        assert!(
            (flags.nonblock | flags.nofollow | flags.directory | flags.cloexec).count_ones() == 4
        );
        i += 1;
    }
};

// The targets the tool is tested and released on must have all flags.
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
const _: () = assert!(HOST.is_some(), "open(2) flags missing for this target");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_system_and_architecture_is_listed_once() {
        for (i, (os, arch, _)) in TABLE.iter().enumerate() {
            for (other_os, other_arch, _) in &TABLE[i + 1..] {
                assert!(
                    !(os == other_os && (arch == other_arch || *arch == "*")),
                    "{os}/{arch} listed twice"
                );
            }
        }
    }

    #[test]
    fn lookup_takes_the_architecture_into_account() {
        assert_eq!(lookup("linux", "x86_64"), Some(LINUX_GENERIC));
        assert_eq!(lookup("linux", "arm"), Some(LINUX_LOW_NOFOLLOW));
        assert_eq!(lookup("linux", "riscv64"), Some(LINUX_GENERIC));
        assert_eq!(lookup("linux", "powerpc64"), Some(LINUX_LOW_NOFOLLOW));
        assert_eq!(lookup("linux", "mips"), Some(LINUX_MIPS));
        assert_eq!(lookup("linux", "sparc64"), Some(LINUX_SPARC));
        assert_eq!(lookup("macos", "aarch64"), Some(APPLE));
        assert_eq!(lookup("linux", "no-such-arch"), None);
        assert_eq!(lookup("windows", "x86_64"), None);
        assert_eq!(lookup("linu", "x86_64"), None);
    }

    /// The values of the host, checked against the kernel: an open with `O_NONBLOCK`
    /// of a FIFO that has no writer returns at once, and an open with `O_NOFOLLOW` of
    /// a symlink fails.
    #[cfg(unix)]
    #[test]
    fn the_host_flags_do_what_they_are_named_for() {
        use std::os::unix::fs::OpenOptionsExt as _;
        // A target outside the table has no flags to test (its callers check before
        // they open); the const assertion above keeps the main systems in the table.
        if HOST.is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("tmt-open-flags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let (done, wait) = std::sync::mpsc::channel();
        let opener = fifo.clone();
        std::thread::spawn(move || {
            let opened = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(O_NONBLOCK)
                .open(&opener);
            let _ = done.send(opened.is_ok());
        });
        let opened = wait.recv_timeout(std::time::Duration::from_secs(10));
        if opened.is_err() {
            // Unblock the thread before failing, so it does not outlive the test.
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        assert_eq!(opened, Ok(true), "O_NONBLOCK must not block on a FIFO");

        let file = dir.join("file");
        std::fs::write(&file, "x").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let through_link = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW)
            .open(&link);
        assert!(through_link.is_err(), "O_NOFOLLOW must refuse a symlink");
        assert!(
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(O_NOFOLLOW)
                .open(&file)
                .is_ok()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// No other module writes out its own value of the two flags: a second table is
    /// how a copy that only knew some architectures was left behind before.
    #[test]
    fn no_other_module_defines_the_flags() {
        fn visit(dir: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, found);
                } else if path.extension().is_some_and(|ext| ext == "rs")
                    && !path.ends_with("open_flags.rs")
                {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (number, line) in text.lines().enumerate() {
                        let line = line.trim_start();
                        if ["const O_NONBLOCK", "const O_NOFOLLOW"].iter().any(|name| {
                            line.starts_with(name) || line.contains(&format!(" {name}"))
                        }) {
                            found.push(format!("{}:{}", path.display(), number + 1));
                        }
                    }
                }
            }
        }
        let mut found = Vec::new();
        visit(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(
            found.is_empty(),
            "open(2) flags defined outside open_flags.rs: {found:?}"
        );
    }

    /// Every Linux and Android target the installed `rustc` knows has an entry. Runs
    /// `rustc --print cfg` once per target (about ten seconds), hence ignored by default;
    /// run it when the toolchain is updated:
    /// `cargo test --lib open_flags -- --ignored`.
    #[test]
    #[ignore = "runs rustc for every Linux/Android target; about ten seconds"]
    fn every_linux_and_android_target_has_flags() {
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let list = std::process::Command::new(&rustc)
            .args(["--print", "target-list"])
            .output()
            .unwrap();
        assert!(list.status.success());
        let mut missing = vec![];
        let mut checked = 0;
        for target in String::from_utf8(list.stdout).unwrap().lines() {
            let cfg = std::process::Command::new(&rustc)
                .args(["--print", "cfg", "--target", target])
                .output()
                .unwrap();
            if !cfg.status.success() {
                continue;
            }
            let cfg = String::from_utf8(cfg.stdout).unwrap();
            let value = |key: &str| {
                cfg.lines()
                    .find_map(|line| line.strip_prefix(&format!("{key}=\"")))
                    .map(|rest| rest.trim_end_matches('"').to_owned())
            };
            let (Some(os), Some(arch)) = (value("target_os"), value("target_arch")) else {
                continue;
            };
            if os != "linux" && os != "android" {
                continue;
            }
            checked += 1;
            if lookup(&os, &arch).is_none() {
                missing.push(format!("{target} ({os}/{arch})"));
            }
        }
        assert!(checked > 50, "only {checked} Linux/Android targets found");
        assert!(missing.is_empty(), "no open(2) flags for: {missing:?}");
    }
}
