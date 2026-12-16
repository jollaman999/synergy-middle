#!/bin/bash
# Inside the container: stop what setup.sh started (by the recorded PIDs).
for f in fc relay fs; do
  [ -f /tmp/$f.pid ] && kill "$(cat /tmp/$f.pid)" 2>/dev/null
  rm -f /tmp/$f.pid
done
true
