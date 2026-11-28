# ncc

A compiler for the NC programming language. NC source is compiled to C23 and handed to
the system C compiler (`$CC`, falling back to `cc`).

- Language reference: [docs/syntax/](docs/syntax/)
- Compiler behaviour and CLI: [docs/compiler.md](docs/compiler.md)
- Language design changes since the spec: [docs/design-updates.md](docs/design-updates.md)
- Tooling clarifications: [docs/FIXME.md](docs/FIXME.md)
- Implementation notes: [docs/design.md](docs/design.md)

## Building

```bash
cargo build --release
```

## Installing

```bash
./install.sh
```

This builds ncc and installs it under `~/.local`:

- `~/.local/bin/ncc`: the compiler (add `~/.local/bin` to your `PATH`)
- `~/.local/share/nc/std/`: the standard library, from [`std/`](std/), imported as `"std/..."`
- `~/.local/share/nc/libc/`: the libc bindings, from [`libc/`](libc/), imported as `"libc/..."`

`~/.local/share/nc` is the NC home, where ncc looks for `std/` and `libc/`. It follows
`$XDG_DATA_HOME` when that is set (`$XDG_DATA_HOME/nc`), and `$NC_HOME` overrides it entirely;
set either both when installing and when running ncc.

## Usage

```bash
ncc init --name demo        # create .nc/config.toml, .gitignore and main.nc
ncc run main.nc             # build to a temporary executable and run it
ncc run -r main.nc          # same, in release mode
ncc build main.nc           # produce ./main
ncc build -f c main.nc      # produce ./main.c
ncc build -o out.s main.nc  # format inferred from the extension
ncc check main.nc           # type-check only
ncc test main.nc            # run the file's test blocks
ncc lsp                     # start the language server (LSP over stdio)
ncc fmt main.nc             # format in place (--check, -o [out])
```

## Editor support

- [`tooling/tree-sitter-nc`](tooling/tree-sitter-nc): tree-sitter grammar and queries
- [`tooling/zed`](tooling/zed): Zed extension (highlighting, tasks, and the `ncc lsp` language server)

## Tests

```bash
cargo test
```

The end-to-end tests in `tests/programs.rs` compile and run the sample programs in
`tests/programs` (comparing against `.out` files in debug and release mode), check that the
programs in `tests/fail` are rejected with the expected diagnostics, and check runtime
panics in `tests/panic`. Every program that runs is also built in both modes under
AddressSanitizer and UndefinedBehaviorSanitizer, and checked for leaks (by LeakSanitizer on
Linux, by `leaks --atExit` on macOS). `tests/lsp.rs` drives `ncc lsp` over stdio.
