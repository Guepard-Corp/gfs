BEGIN { FS = "\t"; load_codes(); printf "[" }
{
  position[$1]++
  separator = (NR > 1) ? "," : ""
  printf "%s{\"id\":\"default.%s.%s\",\"table_id\":%d,\"schema\":\"default\",\"table\":\"%s\",\"name\":\"%s\",\"ordinal_position\":%d,\"data_type\":\"%s\",\"format\":\"%s\",\"is_identity\":false,\"identity_generation\":null,\"is_generated\":false,\"is_nullable\":true,\"is_updatable\":true,\"is_unique\":false,\"check\":null,\"default_value\":null,\"enums\":[],\"comment\":null}", separator, $1, $2, hash_of($1), $1, $2, position[$1], $3, $3
}
END { print "]" }
