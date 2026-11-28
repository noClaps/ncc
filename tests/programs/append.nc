struct Bag {
  str name
  str[] items
}
mut str s = if {
  @args().len > 0 -> { break "ab" }
  _ -> { break "zz" }
}
s = s <> s
s = s <> "é"
mut str t = s
s = s <> "!"
@println(s)
@println(t)
@println(s.len)
mut int[] a = [1, 2]
mut int[] b = a
a = a <> [3, 4]
a = a <> a
b = b <> []
@println(a)
@println(b)
mut Bag g = Bag{.name = "x", .items = []}
mut int k = 0
int lim = @as(int, @args().len) + 4
while k < lim {
  g.items = g.items <> ["i{k}"]
  g.name = g.name <> "{k}"
  k = k + 1
}
Bag h = g
g.items = g.items <> h.items
@println(g.items)
@println(h.items)
@println(g.name)
fn grow(str x) str {
  mut str out = x
  mut int i = 0
  while i < 3 {
    out = out <> x <> "-"
    i = i + 1
  }
  return out
}
@println(grow("q"))
@println(grow(""))
