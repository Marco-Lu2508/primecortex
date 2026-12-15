#!/bin/sh
# Project test runner (see CONTRIBUTING.md).
if [ "$1" = "--fast" ]; then shift; fi
PYTHONPATH=".:tools" exec python3 -m unittest discover -s tests "$@"
