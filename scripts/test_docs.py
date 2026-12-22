"""Exercise documentation checks in a plain source checkout like CI."""

import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import check_docs


class DocumentationChecks(unittest.TestCase):
    def test_retired_paths_without_vcs_or_build_outputs(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in (".github/workflows/test.yml", "target/build.rs", "sdk/node_modules/test.md"):
                path = root / name
                path.parent.mkdir(parents=True)
                path.write_text(check_docs.RETIRED_PATHS[0])
            errors = []
            with patch.object(check_docs, "ROOT", root), patch.dict(os.environ, PATH=""):
                check_docs.check_retired_paths(errors)
            self.assertEqual(len(errors), 1)
            self.assertIn(".github/workflows/test.yml", errors[0])
