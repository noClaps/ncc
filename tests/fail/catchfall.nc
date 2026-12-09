// expect: This `catch` block can finish without producing a value.
fn f() int! {
  return 1
}
int x = f() catch e {
  @println(e)
}
