// Element stores in loops copy an array that is shared, even when the copy-on-write check
// is made once before the loop.
mut int[] a = [1, 2, 3]
int[] before = a
for i in a {
  a[i] = a[i] * 10
}
@println(before, " ", a)
mut int[][] snaps = []
mut int j = 0
while j < 3 {
  snaps = snaps <> [a]
  a[j] = j
  j = j + 1
}
@println(snaps, " ", a)
mut int[] g = [0, 0, 0]
mut int[] kept = []
fn keep() int {
  kept = g
  return 1
}
for i in g {
  g[i] = keep() + @as(int, i)
}
@println(kept, " ", g)
fn fill(int n) int[] {
  mut int[] xs = [0, 0, 0, 0]
  int[] copy = xs
  mut int i = 0
  while i < n {
    xs[i % 4] = xs[i % 4] + i
    i = i + 1
  }
  return xs <> copy
}
@println(fill(@as(int, @args().len) + 9))
mut int[3] f = [7, 8, 9]
int[3] f0 = f
for i in f {
  f[i] = 0
}
@println(f0, " ", f)
// appending in a loop to an array shared before it, and to one shared inside it
fn grow(int n) int[] {
  mut int[] xs = [1]
  int[] before = xs
  mut int[][] snaps = []
  mut int i = 0
  while i < n {
    xs = xs <> [i, i * 2]
    snaps = snaps <> [xs]
    i = i + 1
  }
  return before <> xs <> snaps[0] <> snaps[n - 1]
}
@println(grow(@as(int, @args().len) + 2))
