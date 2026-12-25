"""The suites that pytest runs, in one command.

    python bench/python/make_wheel.py
    <the python it names> bench/python/run_suites.py --note "nothing else running"

It is run.py with another part, which has a file in bench/results/python/ that is
never written over:

    suites     a whole suite, by the way its tests get their state    suites.txt

    --only PART    this one, or `checker` for the checks alone, which come
                   before every run
    --estimate     tries a few tests of every suite, says how long a run would take
                   with all that is in it, and writes no record
    --trial        a small base, a hundred tests to a suite, one round, nothing
                   written: it shows that the scripts work and says nothing of speed
"""

import run
import suites

if __name__ == "__main__":
    run.__doc__ = __doc__
    run.PARTS = {"suites": suites}
    run.main()
