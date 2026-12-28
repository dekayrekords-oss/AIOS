#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = simulation
cd "$GITHUB_WORKSPACE"
echo "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3  tests/robot-stability/replay.rs" | sha256sum --check
echo "4971ecce6f6c1b189bf30db3efd28178723f12c5efde63d32cd107856491e31d  tests/robot-stability/witness.py" | sha256sum --check
echo "373003c56e7e6a8e1b60cd93ba71cd09eeeeb51fc7ae66c66fce12eae6ec1daf  tests/robot-stability/guest.py" | sha256sum --check
echo "820a960c45250f2b3b9b773587bf9e1b5275cd14a96b86ffa608e63a1ff6d996  tests/robot-stability/runner.py" | sha256sum --check
echo "3231d3f9fc8dabf74ee61d6e910b1c697d8791caa44ce9158a3a42e76d8d3dba  tests/robot-stability/observer.py" | sha256sum --check
echo "171f04d7f67a24a2b497b29561741de4a4ad57282a2a15735de96307716c1124  tests/robot-stability/recovery.py" | sha256sum --check
echo "1ee378e9373c9d819ee0c0460895501a6571246075a722279ee7b7136d3ba4c9  tests/robot-stability/attention.rs" | sha256sum --check
echo "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f  tests/robot-stability/disk.py" | sha256sum --check
echo "03bad089f00240fcd13c6fda6afe2c000899ac487159a648ee50734efd8b4a4e  tests/robot-stability/probe.py" | sha256sum --check
echo "a8f742034859e1a3d2a1fd19026ec3261a25ee9657f9434268e0c259d4ead2b5  tests/robot-stability/display.py" | sha256sum --check
/usr/bin/python3 -I -B -u tests/robot-stability/guest.py simulation
