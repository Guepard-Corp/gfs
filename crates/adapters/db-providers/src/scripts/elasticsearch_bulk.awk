BEGIN {
  header_prefix = "{\"gfs_index\":\""
  action_prefix = "{\"index\":{\"_index\":\""
  expecting = "action"
}
step == "keep" && FILENAME == created_file { created[$0] = 1; next }
step == "keep" {
  if (expecting == "action") {
    rest = substr($0, length(action_prefix) + 1)
    keep = (substr(rest, 1, index(rest, "\"") - 1) in created)
    expecting = "source"
  } else {
    expecting = "action"
  }
  if (keep) print
  next
}
expecting == "source" { print > documents; expecting = "action"; next }
index($0, header_prefix) == 1 { print > headers; next }
index($0, action_prefix) == 1 { print > documents; expecting = "source"; next }
$0 == "" { next }
{
  print "the bulk file holds a line that is neither an index header nor a document action" > "/dev/stderr"
  failed = 1
  exit 1
}
END {
  if (step == "split" && !failed && expecting == "source") {
    print "the bulk file ends with a document action and no document" > "/dev/stderr"
    exit 1
  }
}
