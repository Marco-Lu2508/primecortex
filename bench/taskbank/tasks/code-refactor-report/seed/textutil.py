"""Text helpers."""
import re


def slugify(value):
    text = "" if value is None else str(value)
    return re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")
