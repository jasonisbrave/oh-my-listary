"""oh-my-listary 无控制台启动器：双击本文件即可运行常驻实例。"""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from oml.main import main, show_startup_error


def _launch() -> int:
    try:
        return main(["run"])
    except Exception:
        import traceback

        show_startup_error(traceback.format_exc())
        return 1


raise SystemExit(_launch())
