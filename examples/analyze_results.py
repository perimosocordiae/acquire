#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = [
#     "matplotlib",
#     "numpy",
#     "pandas",
#     "scipy",
# ]
# ///
from collections.abc import Sequence
import sys
import numpy as np
import pandas as pd
import matplotlib.pyplot as plt
import scipy.stats as st


def main():
    scores = pd.read_csv(sys.stdin, header=None)
    num_games, num_players = scores.shape
    print("Per game scoring")
    print(scores.describe())

    _, axes = plt.subplots(ncols=3, figsize=(15, 5))
    axes[0].violinplot(scores, showextrema=False, widths=0.8)
    scores.plot(kind="box", ax=axes[0], xlabel="AI Player", ylabel="Score")
    axes[0].set_xlabel("AI Player")

    # compute rankings with fair tie handling (1.0 = winner)
    ranks = scores.rank(axis=1, ascending=False, method="average")
    print("\nPer game ranking (1.0 = winner)")
    print(ranks.describe())

    agent_names = scores.columns
    expected = num_games / num_players
    n = num_players + 1
    int_ranks = scores.rank(axis=1, ascending=False, method="min").astype(int)
    hist = pd.DataFrame(
        {
            name: np.bincount(int_ranks[name], minlength=n)[1:] - expected
            for name in agent_names
        },
        index=np.arange(1, n),
    )
    axes[1].axhline(expected, c="k", ls="--")
    hist.plot(
        kind="bar",
        ax=axes[1],
        legend=True,
        xlabel="Rank",
        ylabel="Frequency",
        bottom=expected,
    )

    # compute p-values for test (0) outperforming the others
    p_values = np.array(
        [
            st.wilcoxon(
                scores[agent_names[0]] - scores[name],
                zero_method="pratt",
                alternative="greater",
                mode="approx",
            ).pvalue
            for name in agent_names[1:]
        ]
    )
    print("\np-Values:", p_values)
    if (p_values < 0.05).all():
        print("Test condition is an improvement!")
    elif (p_values > 0.95).all():
        print("Test condition is a regression!")
    else:
        print("Test condition is inconclusive.")

    # compute running Elo ratings
    k = 20.0
    elos = np.zeros((len(scores) + 1, num_players))
    elos[0] = 1500.0
    for i, s in enumerate(scores.values):
        elos[i + 1] = elos[i] + update_elos(elos[i], s, k)
        k = max(0.99 * k, 1.0)
    print("\nFinal Elo ratings:")
    for elo, name in sorted(zip(elos[-1], agent_names), reverse=True):
        print(f"{name}: {elo:.2f}")

    lines = axes[2].plot(elos)
    axes[2].legend(lines, agent_names)
    axes[2].set_xlabel("Games Played")
    axes[2].set_ylabel("Elo rating")
    plt.tight_layout()
    plt.show()



def update_elos(
    current_elos: Sequence[float], game_scores: Sequence[float], elo_k: float
) -> list[float]:
    num_players = len(current_elos)
    elo_change = [0.0] * num_players
    if num_players < 2:
        return elo_change
    pair_k = 2.0 * elo_k / num_players
    for a in range(num_players):
        for b in range(a + 1, num_players):
            expected_a = 1.0 / (1.0 + 10.0 ** ((current_elos[b] - current_elos[a]) / 400.0))
            if game_scores[a] > game_scores[b]:
                actual_a = 1.0
            elif game_scores[a] < game_scores[b]:
                actual_a = 0.0
            else:
                actual_a = 0.5
            delta = pair_k * (actual_a - expected_a)
            elo_change[a] += delta
            elo_change[b] -= delta
    return elo_change


if __name__ == "__main__":
    main()
