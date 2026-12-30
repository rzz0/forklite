"""The one exception a caller of this package has to expect."""


class Refused(Exception):
    """What was asked was not done. The message is written for the model that
    asked: it says why, and what can be done instead."""
