// expect: I expected `int[3]`, but found `int[]`.
int[2] a = [1, 2]
int[] b = [3]
int[3] c = a <> b
