"""Necessary dispatch capacity for the private two-child workflow schedule.

Use independently verified offers and first dispatches from the same window.
This calculation never awards a phase pass. A dispatched job can still fail.
"""
from __future__ import annotations


def dispatch_capacity(seconds: int, offers: dict[str, int], dispatched: dict[str, int]) -> dict:
    """Bound possible completions assuming perfect use of the observed jobs."""
    if type(seconds) is not int or seconds <= 0:
        raise ValueError("Expected a whole number of seconds")
    schedule = {"usage": 52, "status": 26, "chat": 78, "media": 52, "workflow": 52}
    if (not isinstance(offers, dict) or set(offers) != set(schedule)
            or any(type(offers[k]) is not int or offers[k] != rate * seconds
                   for k, rate in schedule.items())):
        raise ValueError("Expected the complete private 260/s offer mix")
    if (not isinstance(dispatched, dict) or set(dispatched) != {"media", "chat"}
            or any(type(n) is not int or n < 0 for n in dispatched.values())
            or dispatched["chat"] > offers["chat"]
            or dispatched["media"] > offers["media"] + 2 * offers["workflow"]):
        raise ValueError("Expected unique initial dispatches within the offer window")

    # Maximize completions at a fixed media count. A direct call costs one
    # media job, a workflow costs two. This is an accounting bound only.
    goal = 250 * seconds
    reads = offers["usage"] + offers["status"]
    direct = min(offers["media"], dispatched["media"])
    pairs = (dispatched["media"] - direct) // 2
    ceiling = reads + dispatched["chat"] + direct + pairs

    # The cheapest way to reach the goal uses every read and one-job call.
    # Each missed chat needs a replacement workflow with two media jobs.
    workflows = goal - reads - offers["chat"] - offers["media"]
    media_floor = offers["media"] + 2 * workflows
    replacements = offers["chat"] - dispatched["chat"]
    conditional = media_floor + 2 * replacements if workflows + replacements <= offers["workflow"] else None
    return {
        "seconds": seconds,
        "target_calls": goal,
        "minimum_media_jobs": media_floor,
        "minimum_total_jobs": media_floor + offers["chat"],
        "minimum_media_given_observed_chat": conditional,
        "observed_media": dispatched["media"],
        "observed_chat": dispatched["chat"],
        "optimistic_max_calls": ceiling,
        "optimistic_max_calls_s": round(ceiling / seconds, 3),
        "unavoidable_shortfall_calls": max(0, goal - ceiling),
    }
