# uv run --no-project --with wordfreq==3.1.1 python scripts/wordfreq_ranks.py data/playable.txt data/ranks.tsv
import sys
from importlib.metadata import version
from wordfreq import word_frequency
words = [w.strip() for w in open(sys.argv[1]) if w.strip()]
freq = {w: word_frequency(w.lower(), "en", wordlist="large") for w in words}
ranked = sorted((w for w in words if freq[w] > 0), key=lambda w: (-freq[w], w))
with open(sys.argv[2], "w") as out:
    out.write(f"# wordfreq={version('wordfreq')} wordlist=large\n")
    for i, w in enumerate(ranked):
        if i == 0 or freq[w] != freq[ranked[i - 1]]:
            rank = i + 1
        out.write(f"{w}\t{rank}\n")
