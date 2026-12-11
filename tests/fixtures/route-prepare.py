import json
import os
from pathlib import Path
import sys


with Path("target/prepare-count").open("a") as count:
    count.write("prepare\n")
result = {"env": {"CHANGED": "\n".join(sys.argv[1:])}}
if "BLESS" in os.environ:
    result["local_only"] = "fixture blessing requires this checkout"
print(json.dumps(result))
