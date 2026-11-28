// Prints of literal text, integers, booleans and strings write to the stream directly, with
// no string builder: one `fprintf` for a line without strings, and the stream locked around
// the calls of one with strings, concatenated ones included.
// reject-c: nc_sb_new(
// reject-c: nc_str_cat(
// expect-c: fprintf(stdout, "n=%lld %s\n", (long long)
// expect-count: 1 flockfile(stdout);
// expect-c: fflush(stdout);
int n = @as(int, @args().len)
str[] argv = @args()
@println("n=", n, " ", n > 1)
@println(argv[0] <> "!", " ", @as(uint, n), "%")
@eprintln("done ", n)
