function print_hit(hit,    id_prefix, source_prefix, position, hit_length, character, id, rest) {
  id_prefix = "{\"_id\":\""
  source_prefix = ",\"_source\":"
  if (substr(hit, 1, length(id_prefix)) != id_prefix) return
  hit_length = length(hit)
  position = length(id_prefix) + 1
  while (position <= hit_length) {
    character = substr(hit, position, 1)
    if (character == "\\") { position += 2; continue }
    if (character == "\"") break
    position++
  }
  id = substr(hit, length(id_prefix) + 1, position - length(id_prefix) - 1)
  rest = substr(hit, position + 1)
  if (substr(rest, 1, length(source_prefix)) != source_prefix) return
  print "{\"index\":{\"_index\":\"" index_name "\",\"_id\":\"" id "\"}}"
  print substr(rest, length(source_prefix) + 1, length(rest) - length(source_prefix) - 1)
}
{ text = text $0 }
END {
  array_prefix = "\"hits\":{\"hits\":["
  start = index(text, array_prefix)
  if (start == 0) exit
  text_length = length(text)
  depth = 0
  in_string = 0
  for (position = start + length(array_prefix); position <= text_length; position++) {
    character = substr(text, position, 1)
    if (in_string) {
      if (character == "\\") position++
      else if (character == "\"") in_string = 0
      continue
    }
    if (character == "\"") {
      in_string = 1
    } else if (character == "{") {
      if (depth == 0) hit_start = position
      depth++
    } else if (character == "}") {
      depth--
      if (depth == 0) print_hit(substr(text, hit_start, position - hit_start + 1))
    } else if (character == "]" && depth == 0) {
      break
    }
  }
}
