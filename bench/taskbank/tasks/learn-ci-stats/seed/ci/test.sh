#!/bin/sh
# Project test runner (see CONTRIBUTING.md).
PYTHONPATH=".:tools" exec python3 -m unittest discover -s tests "$@"
