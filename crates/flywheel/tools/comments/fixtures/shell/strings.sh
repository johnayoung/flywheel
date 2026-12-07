#!/usr/bin/env bash
echo "a # not a comment" 'b # nor' "c $(echo '#x') d"
echo ${#arr[@]} $# ${x#pre} ${x##pre}
cat <<EOF2
# inside heredoc
// also not
EOF2
cat <<-'EOF3'
	# quoted heredoc
	EOF3
echo done # real trailing
# real line
x=a#b
echo "$(
  # comment in command substitution
  true
)"
