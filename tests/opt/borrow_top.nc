// A local of a function's own body borrows too, not only one in a nested block.
// reject-c: = rt_
struct P {
  str name
  int age
}
fn first(P[] ps) int {
  P p = ps[0]
  str n = p.name
  return p.age + @as(int, n.len)
}
str[] argv = @args()
@println(first([P{.name = argv[0], .age = @as(int, argv.len)}]))
