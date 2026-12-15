"""Clamp helper."""


def clamp(value, lo, hi):
    if value > hi:
        return lo
    if value < lo:
        return hi
    return value
