#!/usr/bin/env python3
"""Points a Droidloom source lock at locally built base images: lock.py LOCK IMAGES TARGET ABI"""
import hashlib, json, re, subprocess, sys
from pathlib import Path

lock_path, images, target, abi = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3], sys.argv[4]


def read(path):
    return subprocess.run(["dump.erofs", "--cat", "--path=" + path, images / "system.img"],
                          capture_output=True, check=True).stdout


def sha256(path):
    with open(path, "rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


properties = dict(re.findall(r"^([\w.]+)=(.*)$", read("/system/build.prop").decode(), re.M))
framework = read("/system/framework/framework-res.apk")
number = properties["ro.build.version.incremental"]
lock = json.loads(lock_path.read_text())
lock["aosp_ci_base"].update({
    "service": "local GrapheneOS build",
    "branch": number,
    "target": target,
    "build_number": number,
    "build_id": properties["ro.build.id"],
    "sdk": int(properties["ro.build.version.sdk"]),
    "security_patch": properties["ro.build.version.security_patch"],
    "cpu_abi": abi,
    "artifact_page_url": "https://grapheneos.org/releases#" + number,
    "artifact_name": f"grapheneos-{number}-local.zip",
    "artifact_size": 0,
    "artifact_sha256": "0" * 64,
    "framework_res": {
        "path": "system/framework/framework-res.apk",
        "size": len(framework),
        "sha256": hashlib.sha256(framework).hexdigest(),
    },
    "partitions": {name + "_a": sha256(images / f"{name}.img") for name in ("system", "system_ext", "product")},
})
lock_path.write_text(json.dumps(lock, indent=2) + "\n")
print("updated", lock_path)
