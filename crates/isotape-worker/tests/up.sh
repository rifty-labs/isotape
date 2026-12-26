#!/bin/sh
# For starter.rs: says when it is up, and then changes nothing. `>&2` would make the shell keep one descriptor more for a moment.
echo up
while read line; do :; done
