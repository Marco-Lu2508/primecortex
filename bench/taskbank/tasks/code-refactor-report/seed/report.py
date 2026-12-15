"""Report title helpers."""
import re


def slugify(value):
    return re.sub(r"[^a-z0-9]+", "-", value.lower()).strip("-")


def report_slug(title):
    return slugify(title)
