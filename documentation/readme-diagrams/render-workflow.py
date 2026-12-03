#!/usr/bin/env python3
"""Render the five stages shown in slides 3–7 for the README."""

from pathlib import Path
import subprocess
import tempfile

WIDTH = 840
HEIGHT = 322
OUTPUT = Path(__file__).resolve().parents[2] / ".github/assets/fluent-workflow.gif"


def text(x, y, value, size, *, anchor="middle", color="#202725", weight="400"):
    return (
        f'<text x="{x}" y="{y}" text-anchor="{anchor}" font-size="{size}" '
        f'font-weight="{weight}" fill="{color}">{value}</text>'
    )


def node(x, y, width, label, *, learning=False):
    fill = "#e6f1ed" if learning else "#f7f8f7"
    outline = "#8aada3" if learning else "#bbc7c2"
    lines = label.split("\n")
    center = x + width / 2
    labels = (
        text(center, y + 30, label, 18, weight="600")
        if len(lines) == 1
        else "".join(
            text(center, y + 20 + 19 * i, line, 18, weight="600")
            for i, line in enumerate(lines)
        )
    )
    return (
        f'<rect x="{x}" y="{y}" width="{width}" height="48" rx="7" '
        f'fill="{fill}" stroke="{outline}"/>'
        + labels
    )


def arrow(path):
    return (
        f'<path d="{path}" fill="none" stroke="#386359" stroke-width="1.8" '
        'stroke-linejoin="round" marker-end="url(#arrow)"/>'
    )


def action(x, y, label):
    return text(x, y, label, 14, color="#38564f")


def frame(stage):
    elements = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{HEIGHT}" '
        f'viewBox="0 0 {WIDTH} {HEIGHT}">',
        '<defs><marker id="arrow" viewBox="0 0 8 8" refX="7" refY="4" '
        'markerWidth="6" markerHeight="6" orient="auto">'
        '<path d="M0 0 L8 4 L0 8 Z" fill="#386359"/></marker></defs>',
        f'<rect width="{WIDTH}" height="{HEIGHT}" fill="#ffffff"/>',
        '<g font-family="Arial, sans-serif">',
        node(178, 121, 130, "Observations"),
        node(287, 251, 250, "Released / Deployed Code"),
        arrow("M138 145 H170"),
        arrow("M279 275 H72 V226"),
        action(175, 297, "Use, observe"),
    ]
    for index, signal in enumerate(
        ["Ideas", "Production logs", "Agent traces", "User feedback", "Security issues"]
    ):
        elements.append(text(23, 148 + index * 17, signal, 15, anchor="start"))

    if stage >= 2:
        elements += [
            node(350, 121, 116, "Work Items"),
            arrow("M312 145 H343"),
            action(329, 107, "Refine, design, specify"),
        ]
    if stage >= 3:
        elements += [
            node(507, 121, 148, "Merge\nCandidates"),
            arrow("M470 145 H500"),
            action(482, 107, "Build, test, review"),
        ]
    if stage >= 4:
        elements += [
            node(699, 121, 118, "Learnings", learning=True),
            arrow("M659 145 H692"),
            action(676, 107, "Learn"),
            arrow("M581 114 V55 H243 V114"),
            action(412, 43, "Learn"),
        ]
    if stage >= 5:
        elements += [
            node(689, 251, 128, "Merged Code"),
            arrow("M753 176 V244"),
            action(780, 211, "Land"),
            arrow("M682 275 H545"),
            action(600, 297, "Release"),
        ]
    elements.append("</g></svg>")
    return "\n".join(elements)


def render():
    with tempfile.TemporaryDirectory() as directory:
        scratch = Path(directory)
        for stage in range(1, 6):
            svg = scratch / f"frame-{stage}.svg"
            svg.write_text(frame(stage), encoding="utf-8")
            command = [
                "rsvg-convert", "--width", str(WIDTH * 2), "--output",
                str(svg.with_suffix(".png")), str(svg),
            ]
            subprocess.run(command, check=True)
        subprocess.run([
            "ffmpeg", "-v", "error", "-y", "-framerate", "1/2",
            "-start_number", "1", "-i", str(scratch / "frame-%d.png"),
            "-filter_complex",
            "[0:v]split[a][b];[a]palettegen=stats_mode=full[p];[b][p]paletteuse=dither=none",
            "-loop", "0", "-final_delay", "300", str(OUTPUT),
        ], check=True)


if __name__ == "__main__":
    render()
