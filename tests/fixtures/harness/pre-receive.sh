#!/bin/sh
# The pre-receive hook of each bare repository of a test world, which git
# runs in the repository, `$STUB_ROOT/forge/<owner>/<name>.git`. It waits
# while the hold lever `push` is held, then refuses the push with the text
# of the repository's refusal file when it has one, both under
# `$STUB_ROOT`, so a copied world keeps them.
[ -n "$STUB_ROOT" ] || exit 0

repository=$(pwd -P)
repository=${repository#"$STUB_ROOT/forge/"}
repository=${repository%.git}

hold="$STUB_ROOT/stub/holds/push"
if [ -e "$hold" ]; then
  echo $$ >>"$hold.started"
  while [ -e "$hold" ]; do sleep 0.05; done
fi

refusal="$STUB_ROOT/stub/refuse-pushes/$repository"
if [ -e "$refusal" ]; then
  cat "$refusal" >&2
  echo >&2
  exit 1
fi
