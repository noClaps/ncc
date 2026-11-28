// `for` loops over arrays the body stores into or reassigns, over a call's result, and over
// a map the body changes.
int n = @as(int, @args().len) * 200
mut int[] a = []
mut int k = 0
while k < n {
  a = a <> [k]
  k = k + 1
}
mut int r = 0
while r < 20 {
  for i in a {
    a[i] = a[i] + 1
  }
  r = r + 1
}
mut int s = 0
for i in a {
  s = s + a[i]
}
@println(s)
fn mk(int m) int[] {
  return if {
    m <= 0 -> { break [] }
    _ -> { break mk(m - 1) <> [m] }
  }
}
for i in mk(3) {
  @println(i)
}
[str]int m = ["a": 1, "b": 2]
mut [str]int m2 = m
for key in m2 {
  m2[key] = m2[key] + 10
  m2["z"] = 0
}
@println(m["a"], " ", m2["a"], " ", m2.len)
mut int[] b = [1, 2, 3]
for i in b {
  b = [9]
  @println(i)
}
