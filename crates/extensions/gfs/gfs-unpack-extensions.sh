#!/bin/sh
set -eu

dir="${GFS_EXTENSIONS_DIR:-/var/lib/postgresql/data/.guepard_extensions}"
manifest="$dir/installed.json"
[ -f "$manifest" ] || exit 0

fail() {
  echo "gfs-unpack-extensions: $*" >&2
  exit 1
}

entries=$(perl -MJSON::PP -e '
  local $/;
  open(my $handle, "<", $ARGV[0]) or die "cannot open: $!\n";
  my $manifest = eval { JSON::PP->new->decode(<$handle>) } or die "not valid JSON\n";
  ref $manifest eq "HASH" or die "not a JSON object\n";
  ($manifest->{version} // "") eq "1" or die "unsupported version\n";
  ref $manifest->{extensions} eq "ARRAY" or die "extensions is not an array\n";
  for my $entry (@{ $manifest->{extensions} }) {
    ref $entry eq "HASH" or die "an entry is not an object\n";
    my ($archive, $sha256) = ($entry->{archive} // "", $entry->{sha256} // "");
    !ref $archive && $archive =~ /\A[a-z][a-z0-9_.-]*\.tar\.zst\z/
      or die "refused archive name\n";
    !ref $sha256 && $sha256 =~ /\A[0-9a-f]{64}\z/ or die "refused sha256 of $archive\n";
    print "$sha256 $archive\n";
  }
' "$manifest" 2>&1) || fail "invalid $manifest: $entries"

[ -n "$entries" ] || exit 0
[ "$(id -u)" = 0 ] \
  || fail "the container must start as root to load the extensions recorded in $manifest"

while read -r sha256 archive; do
  path="$dir/$archive"
  [ -f "$path" ] && [ ! -L "$path" ] || fail "archive $archive is missing from $dir"
  actual=$(sha256sum "$path" | cut -d' ' -f1)
  [ "$actual" = "$sha256" ] \
    || fail "archive $archive is corrupt: sha256 $actual, expected $sha256"
  tar --zstd -xf "$path" -C / --no-same-owner \
    || fail "archive $archive could not be unpacked"
done <<LIST
$entries
LIST

ldconfig
