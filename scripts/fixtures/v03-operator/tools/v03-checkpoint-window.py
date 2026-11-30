# SPDX-License-Identifier: Apache-2.0
"""Give the operator time to interrupt this step after triage finishes."""
import json
import sys
import time

summary = json.load(sys.stdin)
time.sleep(45)
json.dump(summary, sys.stdout)
