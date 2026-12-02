# The build script of the flake's `checks.tests`: runs `bb test` in a
# writable copy of the tree `$src`, with `$TMPDIR` as the home directory,
# and makes `$out` when every test passes.
export HOME="$TMPDIR"
cp -r "$src" source
chmod -R u+w source
cd source
bb test
touch "$out"
