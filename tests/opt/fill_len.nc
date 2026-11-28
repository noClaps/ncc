// The length of an array filled in a loop follows its counter: after the loop it is at least
// the bound, so indices below the bound are in bounds, loads and stores alike.
// reject-c: out of bounds
fn sieve(int n) int {
  mut bool[] p = []
  mut int i = 0
  while i < n {
    p = p <> [true]
    i = i + 1
  }
  mut int count = 0
  mut int j = 2
  while j < n {
    if {
      p[j] -> {
        count = count + 1
        mut int k = j * j
        while k < n {
          p[k] = false
          k = k + j
        }
      }
      _ -> {}
    }
    j = j + 1
  }
  return count
}
fn pairs(int n) int {
  mut int[] xs = [0]
  mut int i = 1
  while i <= n {
    xs = xs <> [i]
    xs[i] = xs[i - 1] + 1
    i = i + 1
  }
  return xs[n]
}
int n = @as(int, @args().len) * 100
@println(sieve(n), " ", pairs(n))
