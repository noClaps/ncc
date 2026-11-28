// A loop that stores into a map, and cannot share it, makes it unique once before the loop
// and stores through `nc_map_slot_u`, as it does for arrays; so do the stores after a store.
// expect-order: nc_map_unique(&v ;; for (uint64_t
// expect-count: 1 nc_map_unique(&
// expect-count: 0 nc_map_slot(&
fn tally(str[] words) [str]int {
  mut [str]int m = ["": 0]
  for i in words {
    m[words[i]] = @as(int, i)
  }
  m["first"] = 1
  m["second"] = 2
  return m
}
@println(tally(@args()).len)
