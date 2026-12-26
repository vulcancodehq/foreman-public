#!/bin/sh
dir=${0%/*}
name=${0##*/}
printf '%s\n' "$name $*" >> "$dir/calls"
. "$dir/$name.body"
