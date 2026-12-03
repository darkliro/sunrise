#!/usr/bin/env python3
"""Minimal repro: ent:ominous_item_spawner differs across a Sunrise save/reload (Wave-2 scale-up)."""
import sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from tools.repro_wave2_anvil_case import main
if __name__ == '__main__':
    sys.exit(main('ent:ominous_item_spawner'))
