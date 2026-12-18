"""oml.search 的回归测试：单词分数与改造前一致，多词查询按词拆分求和。"""

from __future__ import annotations

import unittest

from oml.search import _subsequence_score, rank_windows, score_window
from oml.windows import WindowItem


def _edge_item(title: str = "OpenCode - 个人 - Microsoft Edge") -> WindowItem:
    return WindowItem(
        hwnd=1,
        title=title,
        class_name="Chrome_WidgetWin_1",
        pid=123,
        exe_path=r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        exe_name="msedge.exe",
    )


PLAIN = WindowItem(2, "Notepad - notes.txt", "Notepad", 456, r"C:\Windows\System32\notepad.exe", "notepad.exe")
WECHAT = WindowItem(3, "微信", "WeChatMainWndForPC", 789, r"C:\Program Files\Tencent\WeChat\WeChat.exe", "WeChat.exe")


class SingleWordRegressionTests(unittest.TestCase):
    """改造前用原版 search.py 记录的单词查询分数。"""

    def test_subsequence_score_baselines(self):
        title = "OpenCode - 个人 - Microsoft Edge"
        self.assertEqual(_subsequence_score("edge", title), 1094)
        self.assertEqual(_subsequence_score("microsoft edge", title), 1104)
        self.assertEqual(_subsequence_score("个人", title), 1109)
        self.assertEqual(_subsequence_score("OpenCode", title), 1200)
        self.assertEqual(_subsequence_score("opencode", title), 1200)
        self.assertEqual(_subsequence_score("oc", title), 16)
        self.assertEqual(_subsequence_score("notepad notes", "Notepad - notes.txt"), 208)
        self.assertEqual(_subsequence_score("Notepad - notes.txt", "Notepad - notes.txt"), 1200)
        self.assertEqual(_subsequence_score("notes.txt", "Notepad - notes.txt"), 1110)

    def test_score_window_baselines_edge_item(self):
        item = _edge_item()
        self.assertEqual(score_window("edge", item), 1094)
        self.assertEqual(score_window("个人", item), 1109)
        self.assertEqual(score_window("OpenCode", item), 1200)
        self.assertEqual(score_window("opencode", item), 1200)
        self.assertEqual(score_window("oc", item), 16)
        self.assertEqual(score_window("msedge", item), 1200)
        # class_name 命中
        self.assertEqual(score_window("chrome", item), 1200)

    def test_score_window_baselines_other_items(self):
        # 「notepad notes」在原版是整串子序列 208；现在拆成两词求和：1200 + 1110
        self.assertEqual(score_window("notepad notes", PLAIN), 2310)
        self.assertEqual(score_window("notes", PLAIN), 1110)
        self.assertEqual(score_window("notes.txt", PLAIN), 1110)
        self.assertEqual(score_window("微信", WECHAT), 1200)
        self.assertEqual(score_window("wx", WECHAT), 16)
        self.assertIsNone(score_window("edge", PLAIN))
        self.assertIsNone(score_window("notepad", _edge_item()))

    def test_subsequence_score_missing_char_returns_none(self):
        self.assertIsNone(_subsequence_score("xyz", "OpenCode"))


class MultiWordTests(unittest.TestCase):
    def test_both_orders_hit(self):
        item = _edge_item()
        self.assertIsNotNone(score_window("个人 edge", item))
        self.assertIsNotNone(score_window("edge 个人", item))

    def test_word_order_does_not_change_score(self):
        item = _edge_item()
        self.assertEqual(score_window("个人 edge", item), score_window("edge 个人", item))

    def test_multi_word_score_is_sum_of_best_per_word(self):
        item = _edge_item()
        expected = score_window("edge", item) + score_window("个人", item)
        self.assertEqual(score_window("edge 个人", item), expected)

    def test_each_word_matches_across_fields(self):
        item = _edge_item()
        # 一个词命中标题，另一个词命中 exe_name / class_name
        expected = score_window("个人", item) + score_window("msedge", item)
        self.assertEqual(score_window("个人 msedge", item), expected)
        self.assertEqual(score_window("chrome 个人", item), score_window("个人", item) + 1200)

    def test_extra_whitespace_splits_words(self):
        item = _edge_item()
        self.assertEqual(score_window("  edge   个人  ", item), score_window("edge 个人", item))
        self.assertEqual(score_window("\tedge\n个人\t", item), score_window("edge 个人", item))

    def test_any_unmatched_word_means_no_match(self):
        item = _edge_item()
        self.assertIsNone(score_window("edge 不存在的词zzz", item))
        self.assertIsNone(score_window("qqq edge", item))

    def test_single_word_not_in_any_field(self):
        self.assertIsNone(score_window("zzzzzz", _edge_item()))


class ZeroWidthTests(unittest.TestCase):
    def test_zero_width_in_title(self):
        item = _edge_item("Open\u200bCode - 个\u200c人 - Microsoft\u200d Edge\ufeff\u2060")
        self.assertEqual(score_window("edge", item), 1094)
        self.assertIsNotNone(score_window("个人 edge", item))
        self.assertEqual(score_window("opencode", item), 1200)

    def test_zero_width_in_query(self):
        item = _edge_item()
        self.assertEqual(score_window("ed\u200bge", item), 1094)
        self.assertEqual(score_window("个人\u2060 edge", item), score_window("个人 edge", item))

    def test_zero_width_in_exe_and_class(self):
        item = WindowItem(
            hwnd=4,
            title="无标题窗口",
            class_name="Chrome\u200b_WidgetWin_1",
            pid=1,
            exe_path=r"C:\x\msedge.exe",
            exe_name="ms\u200bedge.exe",
        )
        self.assertEqual(score_window("msedge", item), 1200)
        self.assertEqual(score_window("chrome", item), 1200)


class EmptyQueryTests(unittest.TestCase):
    def test_empty_and_whitespace_query_score_zero(self):
        item = _edge_item()
        self.assertEqual(score_window("", item), 0)
        self.assertEqual(score_window("   \t\n ", item), 0)
        self.assertEqual(score_window("\u200b\u200c\u200d\u2060\ufeff", item), 0)

    def test_empty_query_keeps_all_windows_in_rank_order(self):
        items = [_edge_item(), PLAIN, WECHAT]
        ranked = rank_windows("", items, limit=12)
        self.assertEqual(len(ranked), 3)
        self.assertTrue(all(score == 0 for _item, score in ranked))
        titles = [item.title for item, _score in ranked]
        self.assertEqual(titles, sorted(titles, key=str.lower))

    def test_rank_windows_with_multi_word_query(self):
        items = [_edge_item(), PLAIN, WECHAT]
        ranked = rank_windows("edge 个人", items, limit=12)
        self.assertEqual([item.hwnd for item, _s in ranked], [1])
        self.assertEqual(ranked[0][1], score_window("edge 个人", items[0]))


if __name__ == "__main__":
    unittest.main()
