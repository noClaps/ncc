// Release optimisations (inlining, block flattening, copy propagation, range analysis, CSE and
// loop-invariant code motion) must not change what a program does. Values come from the
// command line so that they are not known at compile time.

str[] argv = @args()
int one = @as(int, argv.len)
uint uone = argv.len

// ---- inlining

fn sq(int x) int {
  return x * x
}

fn sum_squares(int n) int {
  mut int s = 0
  mut int i = 0
  while i < n {
    s = s + sq(i) + sq(i)
    i = i + 1
  }
  return s
}
@println(sum_squares(one * 10))

// early returns from inside loops become breaks out of the inlined body
fn find(int[] xs, int x) int {
  for i in xs {
    if {
      xs[i] == x -> { return @as(int, i) }
      _ -> {}
    }
  }
  return -1
}
int[] hay = [5, 7, one + 8, 11]
@println(find(hay, 9))
@println(find(hay, 4))

// a void function with an early return
mut int calls = 0
fn bump(int by) {
  if {
    by == 0 -> { return }
    _ -> {}
  }
  calls = calls + by
}
bump(one)
bump(0)
bump(one * 2)
@println(calls)

// arguments run once, in order, even when the parameter is read twice or never
fn twice(int x) int {
  return x + x
}
fn ignore(int _x) int {
  return 3
}
fn noisy(int x) int {
  @println("noisy {x}")
  return x
}
@println(twice(noisy(one)))
@println(ignore(noisy(one + 1)))

// a throwing function inlined into `try`
fn checked_div(int a, int b) int! {
  if {
    b == 0 -> { throw "divide by zero" }
    _ -> {}
  }
  return a / b
}
fn safe_ratio(int a, int b) int! {
  return try checked_div(a, b) + 1
}
@println(safe_ratio(10, one * 2) catch _ { break -1 })
@println(safe_ratio(10, one - 1) catch e {
  @println("caught: {e}")
  break -2
})

// nested calls and calls in conditions
fn clamp(int x, int lo, int hi) int {
  return if {
    x < lo -> { break lo }
    x > hi -> { break hi }
    _ -> { break x }
  }
}
fn lerp(int a, int b, int t) int {
  return clamp(a + (b - a) * t / 100, a, b)
}
@println(lerp(one, 200, 50))
@println(lerp(one, 200, 150))

// recursive functions are not inlined, but functions they call are
fn depth(int n) int {
  return if {
    n <= 0 -> { break 0 }
    _ -> { break 1 + depth(n - sq(1)) }
  }
}
@println(depth(one * 5))

// function values that are known become direct calls
fn apply((fn(int) int) f, int x) int {
  return f(x)
}
@println(apply(sq, one + 2))

// closures capturing variables stay as they are
mut int counter = one
fn next = fn() int {
  counter = counter + 1
  return counter
}
@println(next() + next())

// strings and arrays through inlined functions
fn greet(str name) str {
  return "hello, {name}"
}
fn total(int[] xs) int {
  mut int s = 0
  for i in xs {
    s = s + xs[i]
  }
  return s
}
@println(greet("nc"))
@println(total([one, 2, 3, 4]))

// ---- range analysis: checks that can fail still fail where they would

fn idx(int[] xs, int i) int {
  return xs[i]
}
@println(idx(hay, one))

mut uint u = 0
mut uint steps = 0
while u < uone * 5 {
  u = u + 2
  steps = steps + 1
}
@println("{u} {steps}")

// a countdown that must not wrap
mut uint down = uone * 3
while down > 0 {
  down = down - 1
}
@println(down)

// division by a known non-zero value
fn halves(int x) int {
  return x / 2 + x % 2
}
@println(halves(one * 7))

// negation and conversions
int neg = -(one * 4)
@println(neg)
@println(@as(uint, one * 3))
@println(@as(int, uone + 4))

// ---- CSE and loop-invariant code motion

fn poly(int x, int y) int {
  int a = (x + y) * (x + y)
  int b = (x + y) * 2
  return a + b + (x + y)
}
@println(poly(one, 2))

fn inv(int n, int k) int {
  mut int s = 0
  mut int i = 0
  while i < n * k {
    s = s + k / 3 + i
    i = i + 1
  }
  return s
}
@println(inv(one * 4, 6))

// a loop that never runs must not evaluate what it would compute
fn unrun(int n, int d) int {
  mut int s = 0
  mut int i = 0
  while i < n {
    s = s + 100 / d
    i = i + 1
  }
  return s
}
@println(unrun(one - 1, one - 1))

// values that change in the loop are recomputed
fn changing(int n) int {
  mut int x = 1
  mut int s = 0
  mut int i = 0
  while i < n {
    s = s + x * 3
    x = x + 1
    s = s + x * 3
    i = i + 1
  }
  return s
}
@println(changing(one * 4))

// ---- facts from passed checks

// a bubble sort: each index is checked once per comparison, then stored without checks
fn bubble(int[] input) int[] {
  mut int[] xs = input
  uint n = xs.len
  mut uint i = 0
  while i < n {
    mut uint j = 0
    while j + 1 < n - i {
      if {
        xs[j] > xs[j + 1] -> {
          int t = xs[j]
          xs[j] = xs[j + 1]
          xs[j + 1] = t
        }
        _ -> {}
      }
      j = j + 1
    }
    i = i + 1
  }
  return xs
}
@println(bubble([5, one, 4, 2, 3, 0 - one]))

// ---- whole assignments of split structs

struct Pt {
  int x
  int y
}
fn risky(int i) int! {
  if {
    i % 3 == 0 -> { throw "three" }
    _ -> {}
  }
  return i
}
// a later field that may jump away keeps the earlier ones as they were
fn walk(int n) int {
  mut Pt p = Pt{.x = 0, .y = 0}
  mut int i = 0
  while i < n {
    i = i + 1
    p = Pt{.x = p.x + 1, .y = risky(i) catch _ { continue }}
  }
  return p.x * 100 + p.y
}
@println(walk(one * 10))
// fields are evaluated before any is stored
mut Pt q = Pt{.x = one, .y = one * 2}
q = Pt{.x = q.y, .y = q.x}
@println(q.x, " ", q.y)

// ---- maps made unique once

fn counts(str[] ws) ([str]int, [str]int) {
  mut [str]int m = ["x": 0]
  [str]int before = m
  for i in ws {
    m[ws[i]] = @as(int, i)
  }
  m["x"] = 9
  return (before, m)
}
[str]int before, [str]int after = counts(["a", "b", "a"])
@println(before.len, " ", before["x"], " ", after.len, " ", after["a"], " ", after["x"])

// ---- the element a loop iterates

// the body changes the table or the row index, so it reads them as they are then
fn bump_all(int[][] input) int {
  mut int[][] g = input
  mut int s = 0
  for r in g {
    for c in g[r] {
      g[r][c] = g[r][c] + 1
      s = s + g[r][c]
    }
  }
  mut uint k = 0
  for c in g[k] {
    s = s + g[k][c]
    k = 1
  }
  return s
}
@println(bump_all([[one, 2], [3, 4, 5]]))
