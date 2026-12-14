import runpy
import unittest
from pathlib import Path

judge = runpy.run_path(str(Path(__file__).with_name("fight-check.py")))["judge"]
game = """FIGHT 100 throw 1 bot 0 -1
FIGHT 400 sent 1 bot 20 7
FIGHT 1550 shown - none 0 -1
FIGHT 2000 end - - 200 180"""
bot = """FIGHT 351 shown 1 bot 0 -1
FIGHT 420 applied 1 bot 20 7
FIGHT 1500 throw - none 0 -1
FIGHT 2000 end - - 180 200"""


class Judge(unittest.TestCase):
    def test_pair(self):
        self.assertEqual(judge((game.splitlines(), bot.splitlines())), 0)
        self.assertEqual(judge(tuple(x.replace(" 1 ", " - ").splitlines() for x in (game, bot))), 0)

    def test_reject(self):
        for broken in (bot.replace("180", "181"), bot.replace("shown", "received"),
                       bot.replace("420", "421 applied 1 bot 20 7\nFIGHT 421"),
                       bot.replace("shown 1", "shown 2"), bot.replace("20 7", "20 9"),
                       bot.split("FIGHT 2000")[0], ""):
            self.assertEqual(judge((game.splitlines(), broken.splitlines())), 1)


if __name__ == "__main__":
    unittest.main()
