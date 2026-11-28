// An immutable local copied from an element or field of a variable that outlives it
// unchanged borrows the value instead of retaining and releasing it.
// reject-c: = rt_
// expect-count: 1 nc_P v
struct P {
  str name
  int age
}
fn total(P[] ps) int {
  mut int s = 0
  for i in ps {
    P p = ps[i]
    str n = p.name
    s = s + p.age + @as(int, n.len)
  }
  return s
}
str[] argv = @args()
@println(total([P{.name = argv[0], .age = 1}, P{.name = "yy", .age = @as(int, argv.len)}]))
