// Locals copied from elements and fields, with the source changed, kept or released after
struct P {
  str name
  int[] xs
}
fn keep(P[] ps) P[] {
  mut P[] out = []
  for i in ps {
    P p = ps[i]
    out = out <> [p]
  }
  return out
}
fn changed(int n) str {
  mut P[] ps = [P{.name = "a{n}", .xs = [n]}, P{.name = "b{n}", .xs = []}]
  P p = ps[0]
  ps[0] = P{.name = "c", .xs = [1, 2]}
  ps = []
  return p.name <> " " <> "{p.xs}" <> " " <> "{ps.len}"
}
fn reassigned(int n) str {
  mut str[] ss = ["x{n}", "y{n}"]
  str s = ss[1]
  ss = ss <> ["z"]
  ss[1] = "w"
  return s <> " " <> "{ss}"
}
mut P g = P{.name = "g{@args().len}", .xs = [3]}
fn swap() {
  g = P{.name = "h", .xs = []}
}
fn via_global() str {
  str s = g.name
  swap()
  return s <> " " <> g.name
}
int n = @as(int, @args().len)
P[] kept = keep([P{.name = "k{n}", .xs = [n, n]}])
@println(kept[0].name, " ", kept[0].xs)
@println(changed(n))
@println(reassigned(n))
@println(via_global())
@println(via_global())
