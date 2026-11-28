# Compiler

## Behavior

The compiler should compile NC to C, then hand it off to the system's C compiler to compile to the requested output format. The system's C compiler should be determined from the `CC` environment variable, falling back to the `cc` command. Use standard C23.

In debug mode, the code should be compiled as-is to C without any optimisations. The flags given to the C compiler should also support easy debugging. The C output of the NC compiler should be fairly readable for easier debugging.

In release mode, the code should be optimised heavily, with maximum constant folding and function inlining where it can be proven safe by the compiler. Everything that can be optimised and inlined, should be. For instance, this function:

```nc
fn fibonacci(int n) int {
  mut int a = 0
  mut int b = 1

  mut int i = 0
  while i < n {
    int temp = a + b
    a = b
    b = temp
    i = i + 1
  }
  return a
}

@println(fibonacci(10))
```

should be optimised to

```nc
@println(55)
```

before being compiled.

The compiler does not assume that the backend will do any further optimisations, all optimisations possible from within NC must happen inside the NC compiler.

Some optimisations that are done include:

- Tail-call recursion. A function calling itself in tail position (`return f(...)`, `return try f(...)`, `return if {... -> break f(...)}`, etc.) reuses its stack frame. Calls inside a `lock` are not tail calls, since the lock is held while they run.

## CLI

```
Usage: ncc [init|build|run|check|test|lsp|fmt]

Commands:
  init        Initialises a project.
  build       Compiles the given file.
  run         Executes the given file.
  check       Type-checks the given file.
  test        Run tests in the given file.
  lsp         Starts the language server.
  fmt         Formats the given file.

Options:
  -h, --help  Show this help and exit.
```

```
Usage: ncc build <file>

Compiles the given file.

The output format of the file can also be detected from the extension of the
output file passed to --output.

Arguments:
  <file>                    The file to act upon.

Options:
  -r, --release             Build the file in release mode.
  -f, --format <c|asm|exe>  The format to compile to. (default: exe)
  -o, --output <out>        The file to output to. (default: filename)
  -h, --help                Show this help and exit.
```

```
Usage: ncc run <file> [-- <args>...]

Executes the given file.

This is a shorthand for building the file to an executable, running it, then
deleting the executable.

Arguments:
  <file>                    The file to act upon.
  <args>...                 Arguments passed to the program (see `@args()`).

Options:
  -r, --release             Run the file in release mode.
  -h, --help                Show this help and exit.
```

```
Usage: ncc check <file>

Type-checks the given file.

Arguments:
  <file>      The file to act upon.

Options:
  -h, --help  Show this help and exit.
```

```
Usage: ncc test <file> [-- <args>...]

Run tests in the given file.

Arguments:
  <file>      The file to act upon.
  <args>...   Arguments passed to the test program (see `@args()`).

Options:
  -h, --help  Show this help and exit.
```

```
Usage: ncc init

Initialises a project.

Options:
  --name <name>  Initialises the project with the given name.
                 (default: directory name)
  -h, --help     Show this help and exit.
```

```
Usage: ncc lsp

Starts the language server.

Options:
  -h, --help  Show this help and exit.
```

```
Usage: ncc fmt <file>

Formats the given file.

The file is edited in place.

Arguments:
  <file>              The file to act upon.

Options:
  --check             Checks if the file is formatted. Exits with code 1 if not
                      formatted.
  -o, --output [out]  Write the formatted source to the out file. Writes to
                      stdout if out is - or omitted.
  -h, --help          Show this help and exit.
```

### Project layout

This is the project layout that's created when running `ncc init`. If the `.nc/` directory already exists, the command exits with an error. Existing `main.nc` and `.gitignore` files are never overwritten.

```
.nc/
  config.toml
  deps/
.gitignore
main.nc
```

```toml
# .nc/config.toml
name = "<project name>"
```

```.gitignore
# .gitignore
.nc/deps/
```

```nc
// main.nc
@println("Hello, world!")
```

### Testing

When running `ncc test`, the output should be `PASS name` for passed tests, and `FAIL name: <assert at file:line | error msg | panic msg>`, and then a summary `N passed, M failed`. It should exit with error code 1 if any tests fail.

Only the tests in the given file will run. Any kind of panic will fail a test.

### Building

The default output for `ncc build`, without any specified `-f` or `-o` flags, is the input file name without `.nc`. If `-f` is supplied, then the output file name is the input file name with `.nc` replaced by `.c` or `.s`, depending on the output format. If only `-o` is specified, then the output file format is given by the extension of the output file name: C for `.c`, assembly for `.s` and an executable otherwise. If both `-o` and `-f` are supplied, then the output file name is specified by `-o`, but the format is specified by `-f`.

### Checking

All errors should be shown when checking, both with the CLI and the LSP. Some implementation details, as written by the LLM:

> - The lexer and parser recover at statement boundaries.
>   - When a statement breaks on a later line (for example because of an unclosed bracket) and that line is indented no deeper than the statement, parsing resumes at that line, so it isn't swallowed. The error points at the bracket that was never closed.
>   - When an operator ends a line and the next line fails to parse as its operand while being indented no deeper than the statement, the error is "expected an expression after `+`". Unindented continuations that do parse (`1 +` then `2`) remain valid.
> - Missing or broken imports don't stop the remaining modules from being checked.
> - The checker reports each failing statement or declaration and keeps going. A variable whose initialiser fails is still declared, to avoid follow-up "unknown name" errors.
> - Compile-time panics are reported alongside type errors.
> - Errors are listed in source order, followed by a count.
