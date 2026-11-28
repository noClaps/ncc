// Folds that apply although some inputs are only known at run time (`n` is the argument count).
fn noisy(int x) int {
  @println("noisy ", x)
  return x
}

int n = @as(int, @args().len)
str s = @as(str, n)

// adjacent literal pieces of a print or interpolation
@println("x{1 + 2}y{s}z", " ", 4, '!')
// literals at the end of a `<>` chain
str j1 = s <> "a" <> "b" <> "c"
str j2 = "p" <> s <> "q" <> "r"
@println(j1, " ", j2)
int[] ys = [n] <> [1] <> [2]
@println(ys)
// `.len` of an array literal, and of an immutable variable bound to one
int[] xs = [n, n, n]
@println(xs.len, " ", [n, n].len)
fn local_len() uint {
  int[] zs = [n, n]
  return zs.len
}
@println(local_len())
// indexing an array literal with a constant
@println([n, 5, 7][1], " ", [5, n][1])
// the dropped element has an effect, so it still runs
@println([noisy(n), 2][1])
