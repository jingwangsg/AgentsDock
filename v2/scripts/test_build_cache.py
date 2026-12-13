"""Exercise the two bundle caches with isolated projects and the installed build tools."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class BuildCacheTests(unittest.TestCase):
    def test_renderer_detects_source_environment_and_overwritten_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            project = Path(tmp) / "electron"
            (project.parent / "v2/target").mkdir(parents=True)
            for name in ("renderer", "main", "preload"):
                (project / "src" / name).mkdir(parents=True)
            (project / "node_modules").symlink_to(ROOT / "electron/node_modules")
            (project / "scripts").mkdir()
            # electron-vite resolves build entries relative to the real config path.
            for name in ("scripts/build-wk-renderer.mjs", "electron.vite.config.ts", "package.json"):
                shutil.copyfile(ROOT / "electron" / name, project / name)
            for entry in ("main/index.ts", "preload/index.ts", "preload/notification-popup.ts"):
                (project / "src" / entry).write_text("console.log('fixture')")
            source = project / "src/renderer/index.html"
            output = project / "out/renderer/index.html"

            def build(label):
                result = subprocess.run(
                    ["node", "scripts/build-wk-renderer.mjs"], cwd=project,
                    env={**os.environ, "VITE_CACHE_TEST": label}, check=True, stdout=subprocess.PIPE, text=True,
                )
                return "Reusing verified WKWebView renderer" in result.stdout

            source.write_text("<title>first %VITE_CACHE_TEST%</title>")
            self.assertFalse(build("one"))
            self.assertTrue(build("one"))
            source.write_text("<title>second %VITE_CACHE_TEST%</title>")
            self.assertFalse(build("one"))
            self.assertIn("second one", output.read_text())
            self.assertFalse(build("two"))
            output.write_text("unrelated build")
            self.assertFalse(build("two"))
            self.assertIn("second two", output.read_text())

    def test_gradle_reuses_bundle_only_while_extra_inputs_match(self):
        with tempfile.TemporaryDirectory() as tmp:
            mobile = Path(tmp)
            android = mobile / "android"
            (android / "app").mkdir(parents=True)
            (android / "settings.gradle").write_text("include ':app'")
            (android / "app/build.gradle").write_text("""
                tasks.register('createBundleSideloadReleaseJsAndAssets') {
                    def out = file('bundle')
                    outputs.file(out)
                    doLast { out.text = 'rebuilt' }
                }
            """)
            env = {**os.environ, "JAVA_HOME": "/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home"}
            task = ":app:createBundleSideloadReleaseJsAndAssets"

            def cached():
                result = subprocess.run(
                    [ROOT / "mobile-react/android/gradlew", "--console=plain", "--init-script",
                     ROOT / "v2/scripts/android_bundle_inputs.gradle", task],
                    cwd=android, env=env, text=True, check=True, stdout=subprocess.PIPE,
                )
                return f"{task} UP-TO-DATE" in result.stdout

            self.assertFalse(cached())
            self.assertTrue(cached())
            for path in ("app.json", ".env.production", "assets/icon.png", "pnpm-lock.yaml"):
                (mobile / path).parent.mkdir(exist_ok=True)
                (mobile / path).write_text("changed")
                self.assertFalse(cached(), path)
            env["EXPO_PUBLIC_CACHE_TEST"] = "updated"
            self.assertFalse(cached())
            self.assertTrue(cached())


if __name__ == "__main__":
    unittest.main()
