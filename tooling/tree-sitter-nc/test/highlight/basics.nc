// line comment
// <- comment

/// doc comment
// <- comment.documentation

mut str name = "nc {1 + 2} \n"
//              ^ string
//                 ^ punctuation.special
//                       ^ punctuation.special
//                         ^ string.escape

char ch = '\n'
//        ^ character
//         ^ string.escape

str multi = """
  hello {name}
  """
// ^ string
