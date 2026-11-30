"""Compatibility entry point for the shared stdio fixture."""

import runpy
from pathlib import Path


runpy.run_path(
    Path(__file__).parents[1] / "support" / "fixtures" / "stdio.py",
    run_name="__main__",
)
