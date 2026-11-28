# Compiler design

## Pipeline

1. **Lexing and parsing** (`src/lexer.rs`, `src/parser.rs`): source → AST (`src/ast.rs`).
   Newlines end statements, except after binary operators and inside brackets.
   Interpolated strings are lexed recursively.
2. **Module loading** (`src/modules.rs`): resolves imports, following the rules in
   [design-updates.md](design-updates.md#modules-and-declarations).
3. **Checking** (`src/check/`): name resolution, type checking and generic
   monomorphisation. It also covers closure capture analysis, exhaustiveness and
   control-flow (return/value) analysis, and lowers the AST to a typed IR (`src/tir.rs`).
   Imported modules contribute only the top-level statements that the program needs.
4. **Warnings** (`src/lint.rs`): possible data races in `async` code, unused code, and code after
   a `while` loop that never finishes (no `break`, and a condition that is constant-true, or
   true from the values release propagation knows at the start of every iteration). Loops are
   checked before release folding, by running propagation without changing the program, so
   debug and release builds report the same code.
5. **Compile-time evaluation** (`src/eval.rs`): an interpreter for pure code. In every mode it
   rejects expressions that always panic, such as a call with constant arguments that
   overflows. In release mode it folds constant expressions and pure calls with constant
   arguments into literals, so `@println(fibonacci(10))` becomes `@println(55)`.
   An immutable global whose constant value would be built where its literal is written (an
   array, map or enum value) keeps its variable, except in an expression that folds: indexing
   it in a loop reads the array built once, instead of building it on every iteration.

   Release mode then propagates values through every function body, top-level code
   included. It walks the statements in order and tracks the values of variables known at
   each point, including mutable variables and top-level globals. Globals are tracked only
   when the program spawns no tasks. A call forgets the globals that the called code may
   change. A statement whose inputs are known runs in the interpreter. If it completes with
   no effect, its result is written back as literals. A loop that finishes within the
   interpreter's step budget has thereby been shown to terminate, and becomes assignments of
   the final values of the variables it changes. Other statements have their known
   sub-expressions folded; inside a loop that stays, the variables it changes count as
   unknown. Panics are left to happen at run time. The fibonacci loop above, written as
   top-level code, compiles to `puts("55")`.
6. **Optimisation** (`src/opt/`, release mode only): the C compiler is not relied on to
   optimise. Everything NC's own semantics allow is done here, and the tests build release
   output with the C compiler at `-O0` (`NCC_BACKEND_OPT=0`).
   - *Inlining* (`inline.rs`): every direct call of a function that is not recursive
     (directly or through other functions) is replaced by its body, whatever its size. The
     body becomes a single-arm `if`: `let`s bind the parameters to the arguments, in order,
     and each `return` becomes a `break` out of the `if`. Calls through a known function
     value become direct calls first. A function that throws is inlined only into a `try`,
     which passes its errors on unchanged. Functions with captures or nested functions are
     left alone. Folding and propagation then run again over the inlined code.
   - *Demotion* (`demote.rs`): after inlining, a global that no function still reached from
     `main` or a test reads or writes, declared by one `let` in `main`'s own block, becomes a
     local of `main`. Top-level code then gets what locals get: scalar replacement, hoisting,
     length facts and in-place appends.
   - *Simplification* (`simplify.rs`): an inlined `if` whose only `break` ends its arm is
     spliced into the enclosing block. When it sits inside a larger expression, it is first
     moved into a `let` of its own, provided what runs before it in the statement has no
     effect it could observe. Copies (`let x = y` where `y` cannot change while `x` is
     read) are propagated.
   - *Scalar replacement* (`sra.rs`): a struct or tuple local that is built from a literal
     and only used through its fields (reads `p.x`, stores `p.x = e`) becomes one local per
     field, so inlined struct arguments are no longer built and copied. A local that is
     read whole, assigned anything but a literal, captured, boxed or a parameter is left
     alone. A literal assigned whole stores each field once all of them are evaluated, through
     a temporary for a field that a later one reads or may jump away from. It alternates
     with simplification, whose copy propagation removes the parameter copies inlining
     leaves, and nested literals are split in later rounds.
   - *Iterated elements* (`forbind.rs`): `for c in g[r]` whose body reads `g[r]` again, and
     cannot change `g` or `r` (nor call anything, when one is a global or a shared local),
     binds `g[r]` to a local before the loop and reads that instead. Range analysis then
     knows `c` is below its length, and the C backend borrows the element.
   - *Range analysis* (`checks.rs`): integer locals, and globals between the calls that may
     change them, are tracked as intervals, with facts `x < y` and `x < a.len`. Loop and `if`
     conditions, `assert`s and `and`/`or` operands narrow them, and loops are run to a fixed
     point with widening, which stops a growing bound at the largest index (`int`'s largest less
     one) and a falling one at 0 before giving up on it. Arithmetic that cannot overflow or divide by zero, `int`/`uint`
     conversions that cannot fail, and array indexing that is in bounds are marked
     `EK::Unchecked` and written as the plain C operation. A length compared through
     `@as(int, a.len)`, and an index converted with `@as`, keep their facts. Element stores
     in bounds are marked on their place, and an `int` index known not to be negative becomes
     a `uint`, so only the upper bound is checked. Array lengths are related to integer
     locals too: a known length (from a literal, then shifted by `a = a <> [..]`) and a
     known integer give `a.len == x + c`, which `x = x + k` and appending keep up to date.
     An index below such a known length is in bounds.
     A loop that fills an array as it counts keeps that fact, and its exit condition
     (`x >= n`) then gives `n <= a.len`, so indices `x + k` and those below `n` are in bounds.
     All of this is forgotten when the array or the integer changes in any other way.
     An index that passed its check gives `x + k < a.len` from there on, so reading or storing
     `a[x + k]` again, or `a[x]`, needs no check, and neither does `x + k` itself.
     A subtraction `x - y` needs no check where `y < x` is known (with `y` not negative,
     for `int`).
   - *CSE and LICM* (`cse.rs`): a *value expression* has a primitive type and is built from
     variables nothing else can change, arithmetic, comparisons, numeric conversions,
     lengths, fields and array indexing. When one is evaluated again in a block before its
     variables change, the first evaluation is bound to a local where it runs
     (`EK::Bind`), so a panic still happens there. A value expression in a loop that the loop
     does not change is computed once before it, either when it cannot panic or when the
     loop condition evaluates it before anything else that may panic. Checks dropped by range analysis are
     proven only where they are, so moved code counts them as checked.
7. **Dead code elimination** (`src/dce.rs`, release mode only): removes stores to variables
   that kept code never reads, and discarded expressions, when they have no effect. Effect-free
   code cannot print, call functions, loop, panic or jump (a conversion counts when it keeps
   every value in range, such as `int` to `float`); allocation counts as effect-free,
   because running out of memory is not observable behaviour. A program with no I/O, such as
   `mut int[] a = [1, 2, 3]` then `a = a <> [4]`, compiles to an empty `main`.
   Within a block, an effect-free assignment is also removed when a later assignment
   overwrites it before anything reads it. A `let` overwritten this way is merged into the
   later assignment. Nested blocks that declare nothing are flattened into their parent.
8. **Import tree shaking** (`src/shake.rs`, release mode only): the checker picks the imported
   top-level statements to run before folding, so a use that folding or dead code
   elimination removes can leave an imported initialiser behind. This pass repeats the choice
   on the final program: starting from the entry module's code and tests, it follows the
   functions and globals that kept code references, and drops the imported statements that
   initialise nothing reached. It alternates with dead code elimination until neither
   changes anything. Extern files whose functions are never reached are left out of the
   build. Unreached functions, types and runtime helpers are dropped from the C output by
   name in every mode (`src/cgen/prune.rs`).
9. **C generation** (`src/cgen/`): emits one readable C23 translation unit with the runtime
   embedded (the public header `src/runtime/nc.h`, then the implementation
   `src/runtime/nc_impl.h`), then calls the C compiler. Debug builds use
   `-O0 -g -fno-omit-frame-pointer`; release builds use `-O3 -DNDEBUG`. The C is already
   optimised by then, so `-O3` only adds what depends on the target machine (register
   allocation, instruction selection, vectorisation). `NCC_BACKEND_OPT` overrides the level.
   Release builds also write the checks of integer arithmetic (shifts and powers included:
   a power by squaring, unrolled for a constant exponent), negation, `int`/`uint`
   conversions, array and string indexing (bounds, negative indices, `$` of an empty
   sequence), element stores and slices inline (`ckd_add` and an `nc_panic` call, say)
   instead of calling the runtime's checked helpers, so they cost no call even when the C
   compiler does not inline. What is left to the runtime, such as decoding UTF-8 or copying
   a slice, goes to its unchecked `_u` forms (`nc_str_at_u`); indexing an ASCII string reads
   its byte directly. Debug builds keep the helper calls (`nc_add_i64`, `nc_arr_at`), which
   read more easily.
   A `for` loop reads the length of an array or string, or the keys of a map, once before
   its body runs, so it takes no reference to the value it iterates: element stores in the
   body find the array unshared and write in place, instead of copying it first.
   An element store makes its array unique first (copy-on-write), which is an atomic acquire
   load of the reference count; on every iteration of a loop it keeps the CPU from
   overlapping iterations (8x slower on an Apple M-series loop of `a[i] = ...`). In release
   builds, an array that a loop stores into is made unique once before the loop instead,
   when nothing in the loop can share it again: it is only indexed, sliced, measured and
   iterated there, never read whole or assigned, it is declared outside the loop, and when
   it is a global or a shared local, the loop calls nothing. Pushing an array literal onto it
   (`x = x <> [..]`, below) counts as a store.
   Maps are made unique before such a loop too, and stored into with `nc_map_slot_u`, which
   does not check. Likewise, after a statement stores into an array or map or pushes onto it,
   or a loop made it unique, the statements after it that cannot share it again (by the same
   rules) store into it without checking again.
   Operands (of operators, calls, literals, and the base of an index or slice) are evaluated
   left to right. The C for a value can read its variables after later operands have run,
   so a value that a later operand may change, by assigning a variable it reads or by a call
   when it reads a global or shared local, is first held in a temporary (`o3`, or a retained
   one when it is managed). In `a <> grow()`, where `grow` assigns `a`, the old `a` is used.
   In release builds, an immutable local declared with a variable, or an element or field
   of one, borrows that value instead of retaining it (and releasing it at the end of its
   scope), when the variable was declared before it and nothing in the local's scope can
   change the variable: it is not assigned or stored into there, and when it is a global or
   a shared local, nothing is called. A local that is boxed or captured takes its own
   reference, and so does a local of the outermost block of a function that makes tail
   calls, which replace the parameters it could borrow from.
   Release builds also move a local at its last use: when `let x = y`, `x = y`, `return y`,
   `break y`, or a literal holding `y` there (pushes included) is the last statement of `y`'s
   block to use it, and uses it once, `y`'s reference is handed on instead of retained, and
   it is not released at the end of its scope. So `mut int[] xs = input` with `input` unused
   after it, then a store, writes in place instead of copying the array.
   In every mode, `x = x <> e` on a dynamic array or string, where `x` is a variable or a
   field of one, appends to `x` in place (`nc_arr_cat_into`, `nc_str_cat_into`) when `x` is
   the only reference to its value, growing its buffer geometrically, so a loop of appends
   takes linear time; a shared value is copied as before. An array literal on the right is
   written straight into the reserved room, element by element, without being built.
   Interpolated text is written into a string builder and appended from there
   (`nc_str_sb_into`), without becoming a string of its own, unless building it reads `x`.
   This is done only when `e`
   cannot change `x`: it does not assign `x`, and when `x` is a global or a shared local, it
   calls nothing. Strings record the capacity of their inline buffer (`cap`, 0 for static
   strings) for this. String literals are static, with a reference count that is never
   changed, so release builds store them without retaining them.
   A print builds its line in a string builder and writes it with one call, so concurrent
   prints don't mix. In release builds, a print of literal text, integers, booleans and
   strings (directly, interpolated or concatenated) writes to the stream instead: runs of
   everything but strings as one `fprintf`, strings with `fwrite`, and the stream locked
   (`flockfile`) around more than one call.
   Release builds also shrink the binary without slowing it down. They compile with
   `-ffunction-sections -fdata-sections -fno-asynchronous-unwind-tables -fno-unwind-tables`.
   They link executables with the target's dead-stripping and symbol-stripping flags: on macOS,
   `-Wl,-dead_strip -Wl,-x`; on Linux and the BSDs, `-Wl,--gc-sections -Wl,--as-needed -s`.

## Error reporting

Every phase recovers and keeps going, so a single run reports all errors in source order:
- the lexer skips bad characters;
- the parser skips to the next statement;
- the loader records missing imports;
- the checker drops failing statements but still declares their variables;
- the evaluator reports each expression that always panics.

## Unused code

After a program checks without errors, `lint::unused` reports what is never used (see
[design-updates.md](design-updates.md#unused-code) for the rules). A declaration is used when
the checker's index has a reference to it from anywhere else. The checker records which import
aliases it resolved, and each module's `pub` names. Generic declarations are indexed when
declared, so an uninstantiated generic is reported too. The language server shows the same
diagnostics, faded, with quick fixes.

## Lean output

After generating C, a dead-code pass (`src/cgen/prune.rs`) splits the translation unit
(runtime included) into top-level items. It keeps only the items reachable from `main` and the
standard headers they use. Extern C files are pasted in after pruning, and the runtime items
they name are kept for them.

Code generation also avoids cost the program doesn't need:
- The program's top-level code is the body of C `main` itself.
- Functions never used as values take no closure environment.
- Test-mode failure handling sits behind a hook that only `ncc test` installs.
- Printing literal values writes text computed at compile time with a single `puts`/`fwrite`.

Hello world compiles to `puts("Hello world")` and a binary the same size as the C equivalent.

## Formatter

`ncc fmt` (`src/fmt.rs`) prints the parsed module in a canonical style:
- 2-space indentation, parentheses only where precedence needs them, at most one blank line;
- comments are put back where they were, using the positions the lexer records;
- literals are printed as written;
- multi-line literals stay multi-line;
- lines stay within 100 columns where possible. On a longer line, the outermost list printed on
  one line (call arguments, parameters, array, map or struct literal) gets one entry per line,
  and printing repeats until every line fits. A call whose only argument is a list breaks the
  list instead (`f([` ... `])`).

Files with syntax errors are not formatted. The language server uses the same formatter.

## Language server

`ncc lsp` (`src/lsp/`) speaks LSP over stdio. Each open document is analysed as an entry file,
using the in-memory text of all open documents. At startup every `.nc` file of the workspace is
analysed too, so that diagnostics, references, rename, workspace symbols and the call hierarchy
cover files that are not open. When a file changes, it is analysed again along with the files
that import it and the open documents. A file shows the union of the diagnostics its analyses
found. Each diagnostic carries the document version it was computed for.

The checker records an index (`src/check/index.rs`) while it checks. The index is filled even
when checking stops at an error. It holds:

- declarations, with their scope (for completion), type and mutability;
- references, with their definition and the definition of their type;
- the type of every checked expression, and the members, element type and return type of each
  type (for completion on `a.b[0].c.` chains and hover on expressions);
- inlay hints: parameter names at calls and the types of variables bound by patterns and `for`;
- direct calls between functions (for the call hierarchy).

Features (see [lsp.md](lsp.md) for a comparison with Gleam's language server and rust-analyzer):

| Area | Features |
| --- | --- |
| Diagnostics | parse and type errors, compile-time panics, data-race warnings; unused code and code after a loop that never finishes (as the compiler reports them, faded), unreachable `if` branches (faded), loops that never end (information) |
| Navigation | hover (with `///` doc comments, expression types, builtins, keywords), go to definition, declaration and type definition, references, highlights (including a function's exit points), call hierarchy, selection ranges, document links (imports, externs, `@embed`), document and workspace symbols |
| Editing | completion (scope- and type-aware, struct literal fields, enum variants, module members, modules that are not imported yet (adding the import), import and `@embed` paths, snippets), signature help, rename (also of import aliases; refused when the new name clashes), import updates when a file is renamed, formatting (whole document or range, as minimal edits), folding |
| Display | inlay hints (parameter names, bound variable types, `fn name` after long blocks), semantic tokens |
| Code actions | make a variable mutable, discard a value with `_ =`, rename an unused variable to `_`, remove unused imports, import a module used without an import, fix a misspelt name, generate a missing function or type, create a missing module, make an item of another module public, make a function throwing, fill struct pattern fields, convert `//` ↔ `///`, convert an integer's base, interpolate a selection into its string, extract a constant, match on a call's result, add missing struct fields, add missing `if` branches or a fallback, match on an enum value, extract an expression into a variable, inline a variable |

A request that panics is answered with an error; the server keeps running.

## Runtime representation

| NC type | C representation |
| --- | --- |
| `bool`, `byte`, `int`, `uint`, `float`, `char` | `bool`, `uint8_t`, `int64_t`, `uint64_t`, `double`, `uint32_t` |
| `str`, `error` | `nc_str *` (UTF-8 bytes, refcounted, immutable; `s[i] = c` copies) |
| `T[]`, `T[n]` | `nc_arr *` (refcounted, copy-on-write) |
| `[K]V` | `nc_map *` (open-addressing hash map, refcounted, copy-on-write) |
| `T?` | `struct { bool has; T val; }`, or `nc_cell *` (`NULL` = none) when `T` contains the optional itself |
| `T!` | `struct { nc_str *err; T val; }` (`err == NULL` on success) |
| tuples, structs | C structs, fields by value |
| enums | `uint32_t` tag when no member holds a value, else a pointer to a refcounted tagged union |
| functions | `nc_fn { void *fp; nc_env *env; }` closures |
| `fut T` | `nc_fut *`, run on a worker pool. Awaiting a future that has not started runs it inline. |
| `mutex T` | `nc_mutex *` (pthread mutex plus value) |

Containers are shared by reference count and copied on the first mutation while shared, which
gives them value semantics. Mutable variables captured by nested functions live in heap cells.

## Extern C ABI

The C side of `extern` blocks (the `nc.h` and `nc_gen.h` headers, type mapping and ownership
rules) is described in [design-updates.md](design-updates.md#external-functions-and-c).

The C file is pasted into the program's generated C after a `#line` directive, so C
diagnostics point at the file, and so the C compiler can inline its functions. `nc.h` is the
public part of the runtime (`src/runtime/nc.h`), holding NC's value types, the runtime
functions C code may call, and the optionals and error unions of the built-in types; it needs
nothing else, so a copy can sit next to the C file for editors. `nc_gen.h` is generated during
the build. Each extern function is called without a closure environment.
