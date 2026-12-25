#!/usr/bin/env python3
import os
import sys

with open(sys.argv[1], 'w', encoding='utf-8') as f:
    f.write(os.environ.get('KAON_TEST_A', '') + ' ' + os.environ.get('KAON_TEST_B', ''))
