//! End-to-end tests: compile NC programs with the built `ncc` and compare their output.

use std::path::{Path, PathBuf};
use std::process::Command;

fn ncc() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ncc"))
}

/// An `ncc` command. Release builds are optimised by ncc alone (see `opt`): the C compiler
/// runs at `-O0`.
fn ncc_cmd() -> Command {
    let mut c = Command::new(ncc());
    c.env("NCC_BACKEND_OPT", "0");
    c
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn run(args: &[&str], file: &Path) -> (String, String, i32) {
    let out = ncc_cmd()
        .args(args)
        .arg(file)
        .output()
        .expect("failed to run ncc");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

fn sorted_files(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(ext))
        .collect();
    v.sort();
    v
}

/// `name.out` holds the expected stdout of `ncc run` (debug and release);
/// `name.test.out` holds the expected stdout of `ncc test`.
#[test]
fn programs() {
    let mut dirs = vec![root().join("programs")];
    dirs.push(root().join("programs/modproj"));
    let mut failures = Vec::new();
    for dir in dirs {
        for out in sorted_files(&dir, ".out") {
            let name = out.file_name().unwrap().to_string_lossy().into_owned();
            let expected = std::fs::read_to_string(&out).unwrap();
            let (stem, mode) = match name.strip_suffix(".test.out") {
                Some(s) => (s.to_string(), "test"),
                None => (name.strip_suffix(".out").unwrap().to_string(), "run"),
            };
            let src = dir.join(format!("{stem}.nc"));
            let variants: Vec<Vec<&str>> = if mode == "test" {
                vec![vec!["test"]]
            } else {
                vec![vec!["run"], vec!["run", "-r"]]
            };
            for args in variants {
                let (stdout, stderr, _) = run(&args, &src);
                if stdout != expected {
                    failures.push(format!(
                        "{} ({}):\n--- expected\n{expected}\n--- got\n{stdout}\n--- stderr\n{stderr}",
                        src.display(),
                        args.join(" ")
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Each file in `tests/fail` starts with `// expect: <message>`; `ncc check` must fail with it.
#[test]
fn compile_failures() {
    let mut failures = Vec::new();
    for src in sorted_files(&root().join("fail"), ".nc") {
        let text = std::fs::read_to_string(&src).unwrap();
        let expect = text
            .lines()
            .next()
            .unwrap()
            .strip_prefix("// expect: ")
            .expect("missing expect line")
            .to_string();
        let (_, stderr, code) = run(&["check"], &src);
        let non_snippet: String = stderr
            .lines()
            .filter(|l| !l.contains('|'))
            .collect::<Vec<_>>()
            .join("\n");
        if code == 0 || !non_snippet.contains(&expect) {
            failures.push(format!(
                "{}: expected `{expect}`, got (exit {code}):\n{stderr}",
                src.display()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Files in `tests/panic` declare the expected exit code and a stderr substring.
#[test]
fn runtime_failures() {
    let mut failures = Vec::new();
    for src in sorted_files(&root().join("panic"), ".nc") {
        let text = std::fs::read_to_string(&src).unwrap();
        let mut lines = text.lines();
        let code: i32 = lines
            .next()
            .unwrap()
            .strip_prefix("// expect-exit: ")
            .unwrap()
            .parse()
            .unwrap();
        let err = lines
            .next()
            .unwrap()
            .strip_prefix("// expect-stderr: ")
            .unwrap()
            .to_string();
        for args in [vec!["run"], vec!["run", "-r"]] {
            let (_, stderr, got) = run(&args, &src);
            if got != code || !stderr.contains(&err) {
                failures.push(format!(
                    "{} ({}): expected exit {code} with `{err}`, got exit {got}:\n{stderr}",
                    src.display(),
                    args.join(" ")
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Release folds that need only part of an expression to be constant (`programs/folding.nc`
/// checks that the output is unchanged).
#[test]
fn partial_folds() {
    let dir = std::env::temp_dir().join(format!("ncc-folds-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("folding.c");
    let status = ncc_cmd()
        .args(["build", "-r", "-f", "c", "-o"])
        .arg(&out)
        .arg(root().join("programs/folding.nc"))
        .status()
        .unwrap();
    assert!(status.success());
    let c = std::fs::read_to_string(&out).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    for want in [
        // adjacent literal pieces are written together
        "\"x3y\", 1, 3,",
        "\"z 4!\\n\", 1, 5,",
        // trailing literals of a `<>` chain are joined
        "\"abc\", 0}",
        "\"qr\", 0}",
        "(int64_t[]){1, 2}",
        // `.len` and indexing of array literals
        "puts(\"3 2\")",
        "\"5 %lld\\n\"",
    ] {
        assert!(c.contains(want), "missing `{want}` in the generated C");
    }
    assert_eq!(
        c.matches("nc_str_cat(").count(),
        4,
        "one definition and three calls"
    );
}

#[test]
fn build_formats() {
    let dir = std::env::temp_dir().join(format!("ncc-formats-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = root().join("programs/fib.nc");
    for (fmt, file) in [("c", "fib.c"), ("asm", "fib.s"), ("exe", "fib")] {
        let out = dir.join(file);
        let status = ncc_cmd()
            .args(["build", "-r", "-f", fmt, "-o"])
            .arg(&out)
            .arg(&src)
            .status()
            .unwrap();
        assert!(status.success(), "build -f {fmt} failed");
        assert!(out.is_file(), "{} missing", out.display());
    }
    // format inferred from the output extension
    let out = dir.join("inferred.c");
    let status = ncc_cmd()
        .args(["build", "-o"])
        .arg(&out)
        .arg(&src)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(std::fs::read_to_string(&out).unwrap().contains("int main("));
    let exe = Command::new(dir.join("fib")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&exe.stdout), "55\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_creates_project() {
    let dir = std::env::temp_dir().join(format!("ncc-init-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let status = ncc_cmd()
        .args(["init", "--name", "demo"])
        .current_dir(&dir)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        std::fs::read_to_string(dir.join(".nc/config.toml")).unwrap(),
        "name = \"demo\"\n"
    );
    assert!(dir.join(".nc/deps").is_dir());
    assert_eq!(
        std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
        ".nc/deps/\n"
    );
    let out = ncc_cmd()
        .args(["run", "main.nc"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "Hello, world!\n");
    // a second init refuses
    let status = ncc_cmd().args(["init"]).current_dir(&dir).status().unwrap();
    assert!(!status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Files in `tests/multi` contain several errors; `ncc check` must report all of them, in
/// order (each line of the `.errors` file is a message that must appear).
#[test]
fn all_errors_reported() {
    let mut failures = Vec::new();
    for src in sorted_files(&root().join("multi"), ".nc") {
        let expected = std::fs::read_to_string(src.with_extension("errors")).unwrap();
        let (_, stderr, code) = run(&["check"], &src);
        let mut rest = stderr.as_str();
        for msg in expected.lines() {
            match rest.find(msg) {
                Some(i) => rest = &rest[i + msg.len()..],
                None => failures.push(format!(
                    "{}: missing or out of order `{msg}`:\n{stderr}",
                    src.display()
                )),
            }
        }
        let n = expected.lines().count();
        if code == 0 || (n > 1 && !stderr.contains(&format!("Found {n} errors."))) {
            failures.push(format!(
                "{}: expected {n} errors (exit {code}):\n{stderr}",
                src.display()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Every sample program formats; formatting is idempotent and keeps all comments.
#[test]
fn formatter_round_trip() {
    let mut failures = Vec::new();
    let mut files = sorted_files(&root().join("programs"), ".nc");
    files.extend(sorted_files(&root().join("programs/modproj"), ".nc"));
    files.extend(sorted_files(&root().join("fail"), ".nc"));
    for src in files.into_iter().filter(|f| f.is_file()) {
        let text = std::fs::read_to_string(&src).unwrap();
        let once = ncc_cmd()
            .args(["fmt", "-o", "-"])
            .arg(&src)
            .output()
            .unwrap();
        if !once.status.success() {
            // files with syntax errors on purpose are refused
            continue;
        }
        let formatted = String::from_utf8(once.stdout).unwrap();
        let tmp = std::env::temp_dir().join(format!(
            "ncc-fmt-{}-{}",
            std::process::id(),
            src.file_name().unwrap().to_string_lossy()
        ));
        std::fs::write(&tmp, &formatted).unwrap();
        let check = ncc_cmd()
            .args(["fmt", "--check"])
            .arg(&tmp)
            .status()
            .unwrap();
        if !check.success() {
            failures.push(format!("{}: formatting is not idempotent", src.display()));
        }
        let comments = |s: &str| s.lines().filter(|l| l.contains("//")).count();
        if comments(&text) != comments(&formatted) {
            failures.push(format!("{}: comments changed", src.display()));
        }
        let _ = std::fs::remove_file(&tmp);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn fmt_command() {
    let dir = std::env::temp_dir().join(format!("ncc-fmt-cmd-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.nc");
    std::fs::write(&file, "int  x=1+2\n").unwrap();
    // --check reports unformatted files
    let st = ncc_cmd()
        .args(["fmt", "--check"])
        .arg(&file)
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(1));
    // -o - prints to stdout without touching the file
    let out = ncc_cmd().args(["fmt", "-o"]).arg(&file).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "int x = 1 + 2\n");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "int  x=1+2\n");
    // -o file writes there
    let other = dir.join("b.nc");
    let st = ncc_cmd()
        .args(["fmt", "-o"])
        .arg(&other)
        .arg(&file)
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(std::fs::read_to_string(&other).unwrap(), "int x = 1 + 2\n");
    // default: in place
    let st = ncc_cmd().arg("fmt").arg(&file).status().unwrap();
    assert!(st.success());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "int x = 1 + 2\n");
    let st = ncc_cmd()
        .args(["fmt", "--check"])
        .arg(&file)
        .status()
        .unwrap();
    assert!(st.success());
    // syntax errors are refused
    std::fs::write(&file, "int x = (\n").unwrap();
    let st = ncc_cmd().arg("fmt").arg(&file).status().unwrap();
    assert!(!st.success());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Unused code is a warning in debug builds and an error in release builds.
#[test]
fn unused_code() {
    let dir = std::env::temp_dir().join(format!("ncc-unused-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("main.nc");
    std::fs::write(
        &src,
        "fn dead(int x, int _ok) int {\n  int y = 1\n  return 0\n}\n\
         fn helper() int {\n  return 2\n}\n\
         pub fn api() int {\n  return 3\n}\n\
         struct Unused {\n  int a\n}\n\
         int _quiet = 1\n\
         @println(\"hi\")\n\
         test \"t\" {\n  assert helper() == 2\n}\n",
    )
    .unwrap();
    let expected = [
        (
            "WARNING: UNUSED FUNCTION",
            "The function `dead` is never used.",
        ),
        (
            "WARNING: UNUSED PARAMETER",
            "The parameter `x` is never used.",
        ),
        (
            "WARNING: UNUSED VARIABLE",
            "The variable `y` is never used.",
        ),
        ("WARNING: UNUSED TYPE", "The struct `Unused` is never used."),
    ];
    // debug: warnings, and the program still runs
    let (stdout, stderr, code) = run(&["run"], &src);
    assert_eq!((stdout.as_str(), code), ("hi\n", 0), "{stderr}");
    for (title, msg) in expected {
        assert!(stderr.contains(title), "{title}:\n{stderr}");
        assert!(stderr.contains(msg), "{msg}:\n{stderr}");
    }
    // helpers used by tests, `pub` items and `_` names are not reported
    for quiet in ["helper", "api", "_ok", "_quiet"] {
        assert!(
            !stderr.contains(&format!("`{quiet}`")),
            "{quiet}:\n{stderr}"
        );
    }
    // release: errors, and nothing is built
    let (_, stderr, code) = run(&["build", "-r"], &src);
    assert_ne!(code, 0);
    for (_, msg) in expected {
        assert!(stderr.contains(msg), "{msg}:\n{stderr}");
    }
    assert!(stderr.contains("Found 4 errors."), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `ncc run <file> -- <args>...` and `ncc test <file> -- <args>...` pass the arguments on.
#[test]
fn program_arguments() {
    let dir = std::env::temp_dir().join(format!("ncc-args-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("main.nc");
    std::fs::write(
        &src,
        "str[] a = @args()\nfor i in a {\n  if {\n    i > 0 -> { @println(a[i]) }\n    _ -> {}\n  }\n}\ntest \"sees args\" {\n  assert @args().len == 3\n}\n",
    )
    .unwrap();
    let out = ncc_cmd()
        .args(["run"])
        .arg(&src)
        .args(["--", "one", "two words", "--flag", "-r"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "one\ntwo words\n--flag\n-r\n"
    );
    // `-r` before `--` is still an option of `ncc run`
    let out = ncc_cmd()
        .args(["run", "-r"])
        .arg(&src)
        .args(["--", "x"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "x\n");
    // tests see them too
    let out = ncc_cmd()
        .arg("test")
        .arg(&src)
        .args(["--", "a", "b"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let (stdout, _, code) = run(&["test"], &src);
    assert_ne!(code, 0, "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `src/runtime/nc.h` is usable on its own from C, without warnings.
#[test]
fn public_header_is_standalone() {
    let dir = std::env::temp_dir().join(format!("ncc-header-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let c = dir.join("use.c");
    std::fs::write(
        &c,
        "#include \"nc.h\"\nint main(void) {\n  nc_err_str e = {0};\n  nc_opt_int o = {true, 1};\n  return e.err == NULL && o.has ? 0 : 1;\n}\n",
    )
    .unwrap();
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    // C23 deprecates `_Noreturn`, which some compilers flag under `-Wpedantic`
    for (std, pedantic) in [("c11", "-Wpedantic"), ("c23", "-Wall")] {
        let out = Command::new(&cc)
            .arg(format!("-std={std}"))
            .args([
                "-Wall",
                "-Wextra",
                pedantic,
                "-Werror",
                "-fsyntax-only",
                "-I",
            ])
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/runtime"))
            .arg(&c)
            .output()
            .expect("failed to run the C compiler");
        assert!(
            out.status.success(),
            "{std}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// In release mode, code whose results are never observed is removed entirely.
#[test]
fn release_removes_unobserved_code() {
    let dir = std::env::temp_dir().join(format!("ncc-dce-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let build = |name: &str, src: &str| {
        let nc = dir.join(format!("{name}.nc"));
        let c = dir.join(format!("{name}.c"));
        std::fs::write(&nc, src).unwrap();
        let status = ncc_cmd()
            .args(["build", "-r", "-f", "c", "-o"])
            .arg(&c)
            .arg(&nc)
            .status()
            .unwrap();
        assert!(status.success(), "build of {name} failed");
        std::fs::read_to_string(&c).unwrap()
    };

    let c = build(
        "silent",
        "mut int[] a = [1, 2, 3]\na = a <> [4]\nmut str s = \"x\"\nif {\n  a.len > 2 -> { s = s <> \"y\" }\n  _ -> {}\n}\n",
    );
    assert_eq!(c.trim_end(), "/* Generated by ncc. */\nint main(void) {\n}");

    // stores that depend on input and are printed later, and code that may panic, are kept
    let c = build(
        "kept",
        "mut str[] a = [\"x\"]\na = a <> @args()\n@println(a)\nmut int[] b = [1]\nb[3] = 0\n",
    );
    assert!(c.contains("nc_arr_cat"), "{c}");
    // the store that may panic, with its bounds check written inline
    assert!(c.contains("nc_panic(\"index out of bounds\""), "{c}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Release mode folds top-level code, including loops that run to completion at compile time.
#[test]
fn release_folds_top_level_code() {
    let dir = std::env::temp_dir().join(format!("ncc-fold-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let main = |name: &str, src: &str| {
        let nc = dir.join(format!("{name}.nc"));
        let c = dir.join(format!("{name}.c"));
        std::fs::write(&nc, src).unwrap();
        let status = ncc_cmd()
            .args(["build", "-r", "-f", "c", "-o"])
            .arg(&c)
            .arg(&nc)
            .status()
            .unwrap();
        assert!(status.success(), "build of {name} failed");
        let c = std::fs::read_to_string(&c).unwrap();
        c[c.find("int main(").unwrap()..].trim_end().to_string()
    };

    // the documented example, written as top-level code
    let c = main(
        "fib",
        "mut int a = 0\nmut int b = 1\nmut int i = 0\nwhile i < 10 {\n  int temp = a + b\n  a = b\n  b = temp\n  i = i + 1\n}\n@println(a)\n",
    );
    assert_eq!(c, "int main(void) {\n  puts(\"55\");\n}");

    // `for` loops, strings, arrays and decided `if`s
    let c = main(
        "mixed",
        "int[] xs = [3, 4, 5]\nmut int sum = 0\nmut str s = \"\"\nfor i in xs {\n  sum = sum + xs[i]\n  s = \"{s}{xs[i]}\"\n}\nif {\n  sum > 10 -> { @println(\"{s}: {sum}\") }\n  _ -> { @println(\"small\") }\n}\n",
    );
    assert_eq!(c, "int main(void) {\n  puts(\"345: 12\");\n}");

    // values known before a call that cannot change them stay known after it
    let c = main(
        "call",
        "fn hi() {\n  @println(\"hi\")\n}\nmut int n = 2\nhi()\nn = n * 3\n@println(n)\n",
    );
    assert!(c.contains("puts(\"6\")"), "{c}");

    // a loop that does not finish within the compile-time budget runs at run time
    let c = main(
        "long",
        "mut int i = 0\nwhile i < 100000000 {\n  i = i + 1\n}\n@println(i)\n",
    );
    assert!(c.contains("for (;;)"), "{c}");

    // a loop that panics panics at run time
    let c = main(
        "panics",
        "int[] xs = [1, 2]\nmut int i = 0\nmut int t = 0\nwhile i < 3 {\n  t = t + xs[i]\n  i = i + 1\n}\n@println(t)\n",
    );
    assert!(c.contains("for (;;)"), "{c}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Code after a loop that never finishes is a warning in debug builds and an error in release.
#[test]
fn unreachable_after_endless_loop() {
    let dir = std::env::temp_dir().join(format!("ncc-loops-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let nc = dir.join("main.nc");
    std::fs::write(
        &nc,
        "fn spin() {\n  mut int n = 0\n  while true {\n    n = n + 1\n  }\n  @println(n)\n}\n\
         fn fine() {\n  mut int k = 0\n  while true {\n    k = k + 1\n    if {\n      k > 3 -> { break }\n      _ -> {}\n    }\n  }\n  @println(k)\n}\n\
         fn stuck() {\n  mut int x = 5\n  while x > 0 {\n    @println(\"tick\")\n  }\n  @println(\"stuck\")\n}\n\
         fn counts() {\n  mut int x = 5\n  while x > 0 {\n    x = x - 1\n  }\n  @println(x)\n}\n\
         mut int g = 0\nfn bump() {\n  g = g + 1\n}\n\
         fn changed() {\n  g = 1\n  while g > 0 {\n    bump()\n  }\n  @println(g)\n}\n\
         fine()\nspin()\nstuck()\ncounts()\nchanged()\n",
    )
    .unwrap();
    let msg = "This code is unreachable because the loop before it never finishes.";
    let (_, err, code) = run(&["check"], &nc);
    assert_eq!(code, 0, "{err}");
    // `spin` (constant condition) and `stuck` (`x` is known and never changes); not `counts`,
    // whose loop changes `x`, nor `changed`, whose loop calls code that changes `g`
    assert_eq!(err.matches(msg).count(), 2, "{err}");
    assert!(err.contains("24|   @println(\"stuck\")"), "{err}");
    assert!(err.contains("-- WARNING: UNREACHABLE CODE"), "{err}");
    assert!(err.contains(" 6|   @println(n)"), "{err}");

    let out = dir.join("main.c");
    let (_, err, code) = run(
        &["build", "-r", "-f", "c", "-o", out.to_str().unwrap()],
        &nc,
    );
    assert_ne!(code, 0);
    assert!(err.contains("-- UNREACHABLE CODE"), "{err}");
    assert!(err.contains(msg), "{err}");
    assert!(!out.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Release builds only keep the imported code that the program still uses after folding.
#[test]
fn release_tree_shakes_imports() {
    let dir = std::env::temp_dir().join(format!("ncc-shake-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    let write = |name: &str, src: &str| std::fs::write(dir.join(name), src).unwrap();
    write(
        "lib/ext.c",
        "#include <stdint.h>\nint64_t ext_twice(int64_t x) { return x * 2; }\n",
    );
    write(
        "lib/big.c",
        "#include <stdint.h>\nstatic const char BIG_TABLE[] = \"unused\";\nint64_t ext_big(int64_t x) { return x + (int64_t)sizeof BIG_TABLE; }\n",
    );
    write(
        "lib/m.nc",
        "extern \"./ext.c\" as a {\n  fn twice(int x) int = \"ext_twice\"\n}\n\
         extern \"./big.c\" as b {\n  fn big(int x) int = \"ext_big\"\n}\n\
         fn squares(uint n) uint[] {\n  mut uint[] out = []\n  mut uint i = 0\n  while i < n {\n    out = out <> [i * i]\n    i = i + 1\n  }\n  return out\n}\n\
         pub uint[] TABLE = squares(@args().len + 5)\n\
         pub fn first() uint {\n  return TABLE[1]\n}\n\
         pub fn twice(int x) int {\n  return a.twice(x)\n}\n\
         pub fn big(int x) int {\n  return b.big(x)\n}\n",
    );
    // `first` is only called in a branch that folding removes
    write(
        "main.nc",
        "import { \"./lib/m\" as m }\nbool DEBUG = false\nstr[] args = @args()\nmut int n = 0\nfor _a in args {\n  n = n + 1\n}\n\
         if DEBUG {\n  true -> { @println(m.first()) }\n  _ -> {}\n}\n@println(m.twice(n))\n",
    );
    let nc = dir.join("main.nc");
    let build = |release: bool| {
        let out = dir.join(if release { "release.c" } else { "debug.c" });
        let mut args = vec!["build", "-f", "c", "-o", out.to_str().unwrap()];
        if release {
            args.push("-r");
        }
        let (_, err, code) = run(&args, &nc);
        assert_eq!(code, 0, "{err}");
        std::fs::read_to_string(out).unwrap()
    };

    let debug = build(false);
    assert!(
        debug.contains("TABLE") && debug.contains("ext_big("),
        "{debug}"
    );
    let c = build(true);
    // the unused initialiser and the function it calls, and the extern file never called
    assert!(!c.contains("TABLE"), "{c}");
    assert!(!c.contains("squares"), "{c}");
    assert!(!c.contains("big.c") && !c.contains("ext_big"), "{c}");
    assert!(c.contains("ext_twice(int64_t x)"), "{c}");

    let (out, err, code) = run(&["run", "-r"], &nc);
    assert_eq!((out.as_str(), code), ("2\n", 0), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Each file in `tests/opt` is built to C in release mode and checked against its header:
/// `// expect-c: s` (the C contains `s`), `// reject-c: s` (it does not),
/// `// expect-count: n s` (`s` occurs `n` times outside definitions of the runtime) and
/// `// expect-order: a ;; b` (the first `a` comes before the first `b` that follows the
/// program's first function).
#[test]
fn release_optimisations() {
    let dir = std::env::temp_dir().join(format!("ncc-opt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut failures = Vec::new();
    for src in sorted_files(&root().join("opt"), ".nc") {
        let out = dir.join("out.c");
        let status = ncc_cmd()
            .args(["build", "-r", "-f", "c", "-o"])
            .arg(&out)
            .arg(&src)
            .status()
            .unwrap();
        if !status.success() {
            failures.push(format!("{}: build failed", src.display()));
            continue;
        }
        let c = std::fs::read_to_string(&out).unwrap();
        // the program's own code: from the first NC function or `main` on
        let start = c
            .lines()
            .position(|l| {
                (l.starts_with("static ") && l.contains(" f") && l.ends_with('{'))
                    && l.split_whitespace().any(|w| {
                        let w = w.trim_start_matches('*');
                        w.starts_with('f') && w[1..].starts_with(|c: char| c.is_ascii_digit())
                    })
                    || l.starts_with("int main(")
            })
            .unwrap_or(0);
        let code: String = c.lines().skip(start).collect::<Vec<_>>().join("\n");
        let text = std::fs::read_to_string(&src).unwrap();
        for line in text.lines() {
            let Some(rest) = line.strip_prefix("// ") else {
                continue;
            };
            let name = src.display();
            if let Some(s) = rest.strip_prefix("expect-c: ") {
                if !code.contains(s) {
                    failures.push(format!("{name}: missing `{s}`:\n{code}"));
                }
            } else if let Some(s) = rest.strip_prefix("reject-c: ") {
                if code.contains(s) {
                    failures.push(format!("{name}: unexpected `{s}`:\n{code}"));
                }
            } else if let Some(s) = rest.strip_prefix("expect-count: ") {
                let (n, s) = s.split_once(' ').unwrap();
                let n: usize = n.parse().unwrap();
                let got = code.matches(s).count();
                if got != n {
                    failures.push(format!(
                        "{name}: `{s}` occurs {got} times, not {n}:\n{code}"
                    ));
                }
            } else if let Some(s) = rest.strip_prefix("expect-order: ") {
                let (a, b) = s.split_once(" ;; ").unwrap();
                match (code.find(a), code.find(b)) {
                    (Some(i), Some(j)) if i < j => {}
                    _ => {
                        failures.push(format!("{name}: `{a}` does not come before `{b}`:\n{code}"))
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// A C compiler command with `flags` added, when it can build and run a program with them.
fn cc_with(flags: &str, dir: &Path) -> Option<String> {
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let cmd = format!("{cc} {flags}");
    let src = dir.join("probe.c");
    let exe = dir.join("probe");
    std::fs::write(&src, "int main(void) { return 0; }\n").unwrap();
    let mut parts = cmd.split_whitespace();
    let built = Command::new(parts.next().unwrap())
        .args(parts)
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .status()
        .is_ok_and(|s| s.success());
    (built && Command::new(&exe).status().is_ok_and(|s| s.success())).then_some(cmd)
}

/// The programs that run: those with an expected output (`name.out`) in `tests/programs`, and
/// the release optimisation tests in `tests/opt` and the panicking ones in `tests/panic`, which
/// may stop at a panic.
fn finishing_programs() -> Vec<(PathBuf, Option<String>)> {
    let mut out = vec![];
    for dir in [root().join("programs"), root().join("programs/modproj")] {
        for o in sorted_files(&dir, ".out") {
            let name = o.file_name().unwrap().to_string_lossy().into_owned();
            if name.ends_with(".test.out") {
                continue;
            }
            let src = dir.join(name.replace(".out", ".nc"));
            out.push((src, Some(std::fs::read_to_string(&o).unwrap())));
        }
    }
    for dir in ["opt", "panic"] {
        out.extend(
            sorted_files(&root().join(dir), ".nc")
                .into_iter()
                .map(|s| (s, None)),
        );
    }
    out
}

/// Every program that runs, built in debug and release mode, under
/// AddressSanitizer and UndefinedBehaviorSanitizer: no out-of-bounds or freed memory is
/// touched, nothing is freed twice, and no undefined behaviour happens. Leaks are found by
/// LeakSanitizer where ASan has it (Linux), and by `leaks --atExit` on macOS, on a build
/// without sanitizers. Skipped, with a note, where the C compiler has no sanitizers.
#[test]
fn memory_checks() {
    let dir = std::env::temp_dir().join(format!("ncc-mem-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let macos = cfg!(target_os = "macos");
    let Some(san) = cc_with(
        "-fsanitize=address,undefined -fno-sanitize-recover=all -fno-omit-frame-pointer -g",
        &dir,
    ) else {
        eprintln!("memory_checks: the C compiler has no sanitizers, skipped");
        return;
    };
    let leaks_tool = macos
        && Command::new("leaks")
            .arg("--help")
            .output()
            .is_ok_and(|o| !o.stdout.is_empty() || !o.stderr.is_empty());
    let programs = finishing_programs();
    let failures = std::sync::Mutex::new(Vec::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| {
                loop {
                    let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((src, expected)) = programs.get(k) else {
                        break;
                    };
                    for release in [false, true] {
                        let tag = format!(
                            "{} ({})",
                            src.display(),
                            if release { "release" } else { "debug" }
                        );
                        let exe = dir.join(format!("p{k}{}", if release { "r" } else { "d" }));
                        let errs =
                            check_memory(src, expected.as_deref(), release, &exe, &san, leaks_tool);
                        failures
                            .lock()
                            .unwrap()
                            .extend(errs.into_iter().map(|e| format!("{tag}: {e}")));
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The memory errors and leaks of program `src`, built to `exe`.
fn check_memory(
    src: &Path,
    expected: Option<&str>,
    release: bool,
    exe: &Path,
    san: &str,
    leaks_tool: bool,
) -> Vec<String> {
    let build = |cc: Option<&str>, exe: &Path| {
        let mut c = ncc_cmd();
        c.arg("build");
        if release {
            c.arg("-r");
        }
        if let Some(cc) = cc {
            c.env("CC", cc);
        }
        let out = c.arg("-o").arg(exe).arg(src).output().unwrap();
        out.status
            .success()
            .then_some(())
            .ok_or_else(|| format!("build failed:\n{}", String::from_utf8_lossy(&out.stderr)))
    };
    let mut errs = vec![];
    if let Err(e) = build(Some(san), exe) {
        return vec![e];
    }
    let out = Command::new(exe)
        // macOS's ASan has no leak detection: `leaks` checks there instead
        .env(
            "ASAN_OPTIONS",
            if cfg!(target_os = "macos") {
                "detect_leaks=0"
            } else {
                "detect_leaks=1"
            },
        )
        .env("UBSAN_OPTIONS", "halt_on_error=1:print_stacktrace=1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    // a program with no expected output may stop at a panic (exit 101) or with the exit code
    // its `// expect-exit:` header gives, on purpose; what it still holds then is not leaked
    let code = out.status.code();
    let declared = std::fs::read_to_string(src).ok().and_then(|t| {
        t.lines()
            .find_map(|l| l.strip_prefix("// expect-exit: "))
            .and_then(|n| n.trim().parse().ok())
    });
    let panicked = expected.is_none() && (code == Some(101) || code.is_some() && code == declared);
    if !(out.status.success() || panicked)
        || stderr.contains("Sanitizer")
        || stderr.contains("runtime error:")
    {
        errs.push(format!(
            "sanitizers (exit {:?}):\n{stderr}",
            out.status.code()
        ));
    } else if let Some(exp) = expected
        && stdout != exp
    {
        errs.push(format!(
            "output differs:\n--- expected\n{exp}\n--- got\n{stdout}"
        ));
    }
    if leaks_tool && !panicked {
        let plain = exe.with_extension("plain");
        match build(None, &plain) {
            Err(e) => errs.push(e),
            Ok(()) => {
                let out = Command::new("leaks")
                    .args(["--atExit", "--"])
                    .arg(&plain)
                    .output()
                    .unwrap();
                let report = String::from_utf8_lossy(&out.stdout);
                if !report.contains(" 0 leaks for ") {
                    errs.push(format!("leaks:\n{report}"));
                }
            }
        }
    }
    errs
}

#[test]
fn elm_style_cli_diagnostics() {
    let dir = std::env::temp_dir().join(format!("ncc-elm-diag-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Typo suggestion ("Did you mean?") + Elm header bar + context lines
    let f1 = dir.join("typo.nc");
    std::fs::write(&f1, "int total = 42\nint x = totla + 1\n@println(x)\n").unwrap();
    let (_, err, code) = run(&["check"], &f1);
    assert_ne!(code, 0);
    assert!(err.contains("-- NAMING ERROR --"), "{err}");
    assert!(err.contains("Maybe you meant `total`?"), "{err}");
    assert!(err.contains(" 1| int total = 42"), "{err}");

    // 2. Non-exhaustive enum lists the missing variants and links the enum definition
    let f2 = dir.join("enum_exh.nc");
    std::fs::write(
        &f2,
        "enum Color {\n  Red\n  Green\n  Blue\n}\nColor c = Color.Red\nif c {\n  Color.Red -> {}\n}\n",
    )
    .unwrap();
    let (_, err, code) = run(&["check"], &f2);
    assert_ne!(code, 0);
    assert!(err.contains("-- NON-EXHAUSTIVE IF --"), "{err}");
    assert!(err.contains("Color.Green"), "{err}");
    assert!(err.contains("Color.Blue"), "{err}");
    assert!(err.contains("`Color` is defined here:"), "{err}");

    // 3. Immutable variable assignment points to where it was declared without `mut`
    let f3 = dir.join("immut.nc");
    std::fs::write(&f3, "int count = 1\ncount = 2\n").unwrap();
    let (_, err, code) = run(&["check"], &f3);
    assert_ne!(code, 0);
    assert!(err.contains("-- IMMUTABLE VARIABLE --"), "{err}");
    assert!(
        err.contains("`count` was declared without `mut` here:"),
        "{err}"
    );
    assert!(err.contains("Hint: Declare `count` with `mut`"), "{err}");

    // 4. CLICOLOR_FORCE enables ANSI colors; NO_COLOR disables them
    let colored = ncc_cmd()
        .env("CLICOLOR_FORCE", "1")
        .env_remove("NO_COLOR")
        .args(["check"])
        .arg(&f3)
        .output()
        .unwrap();
    let colored_err = String::from_utf8_lossy(&colored.stderr);
    assert!(
        colored_err.contains("\x1b["),
        "expected ANSI escapes:\n{colored_err}"
    );

    let plain = ncc_cmd()
        .env("CLICOLOR_FORCE", "1")
        .env("NO_COLOR", "1")
        .args(["check"])
        .arg(&f3)
        .output()
        .unwrap();
    let plain_err = String::from_utf8_lossy(&plain.stderr);
    assert!(
        !plain_err.contains("\x1b["),
        "NO_COLOR should suppress ANSI:\n{plain_err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
