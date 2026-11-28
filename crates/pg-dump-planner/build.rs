use std::{
    env,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

fn lock(path: &Path) -> fs::File {
    let file = fs::File::create(path).expect("open native planner cache lock");
    file.lock().expect("lock native planner cache");
    file
}

fn run(command: &mut Command) -> io::Result<()> {
    let status = command
        .status()
        .map_err(|error| io::Error::other(format!("run {command:?}: {error}")))?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "{command:?} exited with {status}"
        )));
    }
    Ok(())
}

fn git(directory: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(directory);
    command
}

fn prepare_source(source: &Path, pin: &str) -> io::Result<()> {
    if !source.is_dir() {
        let _fetch_lock = lock(&source.with_added_extension("fetch.lock"));
        if !source.is_dir() {
            let staging = source.with_added_extension(format!("fetching-{}", std::process::id()));
            fs::create_dir(&staging)?;
            let fetched = (|| {
                run(git(&staging).args(["init", "-q"]))?;
                run(git(&staging).args([
                    "fetch",
                    "--quiet",
                    "--depth",
                    "1",
                    "https://github.com/postgres/postgres.git",
                    pin,
                ]))?;
                run(git(&staging).args(["checkout", "--quiet", "--detach", "FETCH_HEAD"]))?;
                fs::rename(&staging, source)
            })();
            if fetched.is_err() {
                let _ = fs::remove_dir_all(&staging);
            }
            fetched?;
        }
    }
    let revision = git(source).args(["rev-parse", "HEAD"]).output()?;
    if !revision.status.success() || String::from_utf8_lossy(&revision.stdout).trim() != pin {
        return Err(io::Error::other(format!(
            "planner build requires PostgreSQL revision {pin} in {}",
            source.display()
        )));
    }
    run(Command::new("sh").arg("verify_upstream.sh").arg(source))
}

fn brew_prefix(formula: &str) -> Option<PathBuf> {
    let output = Command::new("brew")
        .args(["--prefix", formula])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(PathBuf::from(String::from_utf8(output.stdout).ok()?.trim()))
}

fn add_flag(flags: &mut OsString, flag: &str, path: &Path) {
    if !flags.is_empty() {
        flags.push(" ");
    }
    flags.push(flag);
    flags.push(path);
}

fn build_postgres(source: &Path, build: &Path, pin: &str) -> io::Result<()> {
    let mut cflags = OsString::from("-O2 -fPIC");
    if let Some(extra) = env::var_os("CFLAGS").filter(|value| !value.is_empty()) {
        cflags.push(" ");
        cflags.push(extra);
    }
    let mut cppflags = env::var_os("CPPFLAGS").unwrap_or_default();
    let mut ldflags = env::var_os("LDFLAGS").unwrap_or_default();
    if cfg!(target_os = "macos") {
        if let Some(openssl) =
            brew_prefix("openssl@3").filter(|prefix| prefix.join("include").is_dir())
        {
            add_flag(&mut cppflags, "-I", &openssl.join("include"));
            add_flag(&mut ldflags, "-L", &openssl.join("lib"));
        }
        // A keg-only libpq may be missing from pg_config and pkg-config.
        let target = env::var("TARGET")
            .unwrap()
            .to_ascii_uppercase()
            .replace('-', "_");
        let pq_lib_dir = format!("PQ_LIB_DIR_{target}");
        let pg_config = format!("PG_CONFIG_{target}");
        println!("cargo:rerun-if-env-changed={pq_lib_dir}");
        println!("cargo:rerun-if-env-changed={pg_config}");
        if env::var_os("PQ_LIB_DIR").is_none_or(|path| path.is_empty())
            && env::var_os(pq_lib_dir).is_none()
            && env::var_os(pg_config).is_none()
            && Command::new("pg_config").arg("--version").output().is_err()
            && !Command::new("pkg-config")
                .args(["--exists", "libpq"])
                .output()
                .is_ok_and(|o| o.status.success())
            && let Some(pq) =
                brew_prefix("libpq").filter(|prefix| prefix.join("lib/libpq.dylib").is_file())
        {
            println!(
                "cargo:rustc-link-search=native={}",
                pq.join("lib").display()
            );
        }
    }

    let mut prefix = OsString::from("--prefix=");
    prefix.push(build.join("install"));
    let args = [
        prefix,
        "--with-ssl=openssl".into(),
        "--without-icu".into(),
        "--without-readline".into(),
        "--without-zlib".into(),
    ];
    let flags = [
        ("CFLAGS", &cflags),
        ("CPPFLAGS", &cppflags),
        ("LDFLAGS", &ldflags),
    ];
    let mut configuration = [source.as_os_str().to_owned(), pin.into()]
        .into_iter()
        .chain(args.iter().cloned())
        .chain([
            env::var_os("CC").unwrap_or_default(),
            cflags.clone(),
            cppflags.clone(),
            ldflags.clone(),
        ])
        .chain(
            ["SDKROOT", "MACOSX_DEPLOYMENT_TARGET"]
                .map(|name| env::var_os(name).unwrap_or_default()),
        )
        .collect::<Vec<_>>()
        .join(OsStr::new("\n"));
    configuration.push("\n");
    let stamp = build.join(".pgex-configuration");

    let command = |program: &Path| {
        let mut command = Command::new(program);
        command.current_dir(build).envs(flags).env_remove("PROFILE");
        command
    };
    if !build.join("config.status").is_file()
        || fs::read(&stamp).ok().as_deref() != Some(configuration.as_encoded_bytes())
    {
        run(command(&source.join("configure")).args(args))?;
        fs::write(&stamp, configuration.as_encoded_bytes())?;
    }

    let jobs = env::var_os("NUM_JOBS")
        .filter(|count| !count.is_empty())
        .unwrap_or_else(|| "1".into());
    // Build port and common first so parallel pg_dump submakes share the finished archives.
    for (directory, target) in [
        ("src/backend", "generated-headers"),
        ("src/port", "all"),
        ("src/common", "all"),
        ("src/bin/pg_dump", "all"),
    ] {
        run(command(Path::new("make"))
            .arg("-j")
            .arg(&jobs)
            .args(["-C", directory, target]))?;
    }
    // Differential tests use the stock tools and their matching libpq.
    for directory in ["src/interfaces/libpq", "src/bin/pg_dump"] {
        run(command(Path::new("make")).args(["-C", directory, "install"]))?;
    }
    Ok(())
}

fn main() {
    println!("cargo:rerun-if-changed=native");
    for input in [
        "verify_upstream.sh",
        "upstream-blobs.txt",
        "upstream-revision",
    ] {
        println!("cargo:rerun-if-changed={input}");
    }
    for var in [
        "PG_DUMP_SOURCE",
        "PG_DUMP_BUILD",
        "CC",
        "CFLAGS",
        "CPPFLAGS",
        "LDFLAGS",
        "SDKROOT",
        "MACOSX_DEPLOYMENT_TARGET",
        "PQ_LIB_DIR",
        "OBJCOPY",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    println!("cargo:rerun-if-changed=planner");
    let target = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../target");
    let source = env::var_os("PG_DUMP_SOURCE")
        .map(PathBuf::from)
        .unwrap_or_else(|| target.join("pg-dump-source"));
    let build = env::var_os("PG_DUMP_BUILD")
        .map(PathBuf::from)
        .unwrap_or_else(|| target.join("pg-dump-build"));
    // Debug, release and separate Cargo target directories share this native tree.
    fs::create_dir_all(&build).expect("create native planner build directory");
    let _build_lock = lock(&build.join(".pgex-build.lock"));
    let source = env::current_dir()
        .expect("locate planner crate")
        .join(source);
    fs::create_dir_all(source.parent().unwrap()).expect("create native source cache directory");
    let pin = fs::read_to_string("upstream-revision").expect("read pinned PostgreSQL revision");
    prepare_source(&source, pin.trim()).expect("prepare pinned PostgreSQL sources");
    let source = source
        .canonicalize()
        .expect("resolve PostgreSQL source directory");
    let build = build
        .canonicalize()
        .expect("resolve PostgreSQL build directory");
    build_postgres(&source, &build, pin.trim())
        .expect("build pinned PostgreSQL planner dependencies");
    // Only the vendored sources, pin, and build rules are Cargo inputs.
    // Watching make's outputs here would invalidate this build as it runs.
    let config_path = build.join("src/include/pg_config.h");
    let config =
        std::fs::read_to_string(config_path).expect("read generated PostgreSQL configuration");
    assert!(
        config.lines().any(|l| l == "#define PG_VERSION_NUM 180007"),
        "planner requires PG18.7 build headers"
    );
    let dump = PathBuf::from("native/upstream/src/bin/pg_dump");
    let mut compiler = cc::Build::new();
    compiler
        .include(&dump)
        .include(build.join("src/include"))
        .include(source.join("src/include"))
        .include(source.join("src/interfaces/libpq"))
        .define("FRONTEND", None)
        .warnings(false)
        .opt_level(2)
        .flag("-ffunction-sections")
        .flag("-fdata-sections")
        .file("planner/child_plan.c")
        .file("planner/restore_pass.c");
    for name in [
        "common.c",
        "pg_dump_sort.c",
        "pg_backup_db.c",
        "pg_backup_utils.c",
        "dumputils.c",
    ] {
        compiler.file(dump.join(name));
    }
    // pg_query embeds backend routines with some of the same symbol names
    // (notably palloc). Bind the frontend helpers privately as one object.
    let objects = compiler.compile_intermediates();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let merged = out.join("pg_dump_planner.o");
    let mut link = compiler.get_compiler().to_command();
    let darwin = env::var("CARGO_CFG_TARGET_VENDOR").unwrap() == "apple";
    link.args(["-nostdlib", "-r"]);
    if darwin {
        link.arg("-Wl,-exported_symbol,_pgex_discover_and_plan_schema");
    } else {
        // Keep only code reachable from the planner. The stock CLI also calls
        // OpenSSL directly to generate a restriction key for script output.
        link.args([
            "-no-pie",
            "-Wl,--gc-sections,-u,pgex_discover_and_plan_schema",
        ]);
    }
    link.args(objects);
    for (dir, lib) in [
        ("fe_utils", "pgfeutils"),
        ("common", "pgcommon"),
        ("port", "pgport"),
    ] {
        let archive = build.join("src").join(dir).join(format!("lib{lib}.a"));
        link.arg(archive);
    }
    assert!(
        link.arg("-o")
            .arg(&merged)
            .status()
            .expect("bind planner objects")
            .success()
    );
    if !darwin {
        let objcopy = env::var_os("OBJCOPY").unwrap_or_else(|| "objcopy".into());
        assert!(
            Command::new(objcopy)
                .arg("--keep-global-symbol=pgex_discover_and_plan_schema")
                // GNU ld can retain undefined symbols from discarded sections.
                .arg("--strip-unneeded")
                .arg(&merged)
                .status()
                .expect("localize planner symbols")
                .success()
        );
    }
    cc::Build::new()
        .object(merged)
        .compile("pgex_planner_child");
}
