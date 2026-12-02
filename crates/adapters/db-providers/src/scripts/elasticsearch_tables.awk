BEGIN { load_codes(); printf "[" }
{
  separator = (NR > 1) ? "," : ""
  printf "%s{\"id\":%d,\"schema\":\"default\",\"name\":\"%s\",\"rls_enabled\":false,\"rls_forced\":false,\"bytes\":%d,\"size\":\"%d bytes\",\"live_rows_estimate\":%d,\"dead_rows_estimate\":0,\"comment\":null,\"primary_keys\":[],\"relationships\":[]}", separator, hash_of($1), $1, $3, $3, $2
}
END { print "]" }
