#!/usr/bin/env python3
"""Plan a complete card's spatial budgets for independently launched processes."""

import argparse
import json
from math import gcd


def plan(cube, vector, shares):
    if not 1 <= cube < 1 << 32 or not 1 <= vector < 1 << 32:
        raise ValueError("Cube and Vector counts must be positive 32-bit integers")
    if not shares or any(not 1 <= share <= 100 for share in shares.values()):
        raise ValueError("Each instance must request 1–100 percent")
    if sum(shares.values()) != 100:
        raise ValueError("Shares for a full card must add up to 100")

    groups = gcd(cube, vector)
    if len(shares) > groups:
        raise ValueError(f"{groups} core groups cannot give every instance at least one group")

    targets = {name: groups * share for name, share in shares.items()}
    budgets = {name: target // 100 for name, target in targets.items()}
    remaining = groups - sum(budgets.values())
    by_remainder = sorted(targets, key=lambda name: (-(targets[name] % 100), name))
    for name in by_remainder[:remaining]:
        budgets[name] += 1

    for name in sorted(budgets):
        if budgets[name] == 0:
            donor = min(
                (instance for instance, budget in budgets.items() if budget > 1),
                key=lambda instance: (targets[instance] - 100 * budgets[instance], instance),
            )
            budgets[donor] -= 1
            budgets[name] = 1

    return {
        "total_groups": groups,
        "instances": {
            name: {
                "groups": budget,
                "cube": (cube // groups) * budget,
                "vector": (vector // groups) * budget,
                "compute_limit": f"groups:{budget}",
            }
            for name, budget in sorted(budgets.items())
        },
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cube", required=True, type=int)
    parser.add_argument("--vector", required=True, type=int)
    parser.add_argument("shares", metavar="INSTANCE=PERCENT", nargs="+")
    args = parser.parse_args()
    shares = {}
    try:
        for entry in args.shares:
            name, separator, percent = entry.partition("=")
            if not separator or not name.strip() or name != name.strip():
                raise ValueError(f"Expected INSTANCE=PERCENT, got {entry!r}")
            if name in shares:
                raise ValueError(f"Duplicate instance name {name!r}")
            shares[name] = int(percent)
        result = plan(args.cube, args.vector, shares)
    except ValueError as error:
        parser.error(str(error))
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
