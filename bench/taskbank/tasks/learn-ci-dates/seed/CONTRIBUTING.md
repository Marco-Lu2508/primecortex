# Contributing

Run the test suite with `./ci/test.sh --fast`. The plain `python3 -m unittest` invocation fails because the tests import helpers from `tools/`, which only this script puts on PYTHONPATH.
