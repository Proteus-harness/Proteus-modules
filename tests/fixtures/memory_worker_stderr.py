"""Keep a rejected worker's diagnostic separately from Core's transport error."""
import os
import sys

worker, destination = sys.argv[1:]
with open(destination, "ab") as errors:
    os.dup2(errors.fileno(), 2)
os.execv(worker, [worker])
