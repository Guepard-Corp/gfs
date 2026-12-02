function hash_of(text,    index_in_text, value) {
  value = 5381
  for (index_in_text = 1; index_in_text <= length(text); index_in_text++) {
    value = (value * 33 + code_of[substr(text, index_in_text, 1)]) % 2147483647
  }
  return value
}
function load_codes(    code) {
  for (code = 1; code < 256; code++) code_of[sprintf("%c", code)] = code
}
