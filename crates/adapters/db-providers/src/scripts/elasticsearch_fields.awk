BEGIN { depth = 0 }
{ text = text $0 }
END {
  length_of_text = length(text)
  position = 1
  while (position <= length_of_text) {
    character = substr(text, position, 1)
    if (character == "\"") {
      token = ""
      cursor = position + 1
      while (cursor <= length_of_text) {
        next_character = substr(text, cursor, 1)
        if (next_character == "\\") { token = token substr(text, cursor, 2); cursor += 2; continue }
        if (next_character == "\"") break
        token = token next_character
        cursor++
      }
      position = cursor + 1
      lookahead = position
      while (substr(text, lookahead, 1) ~ /[ \t]/) lookahead++
      if (substr(text, lookahead, 1) == ":") {
        current_key[depth] = token
        position = lookahead + 1
      } else if (depth > 0 && current_key[depth] == "type" && field_path[depth] != "") {
        print index_name "\t" field_path[depth] "\t" token
      }
      continue
    }
    if (character == "{" || character == "[") {
      parent_key = (depth > 0 && kind[depth] == "o") ? current_key[depth] : ""
      depth++
      kind[depth] = (character == "{") ? "o" : "a"
      context[depth] = parent_key
      current_key[depth] = ""
      field_path[depth] = ""
      container[depth] = 0
      if (character == "{" && depth == 2) index_name = parent_key
      if (character == "{" && depth >= 3 && (parent_key == "properties" || parent_key == "fields") && !container[depth - 1]) container[depth] = 1
      if (character == "{" && depth >= 3 && container[depth - 1]) {
        parent_field = (depth >= 4) ? field_path[depth - 2] : ""
        field_path[depth] = (parent_field != "") ? parent_field "." parent_key : parent_key
      }
    } else if (character == "}" || character == "]") {
      depth--
    }
    position++
  }
}
