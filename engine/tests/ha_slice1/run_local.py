#!/usr/bin/env python3
"""Compatibility entrypoint; SeaweedFS remains the default."""
import sys
from run import main

if __name__ == "__main__":
    sys.exit(main())
