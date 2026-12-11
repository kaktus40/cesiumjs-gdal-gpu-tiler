#!/usr/bin/env python3
"""Generate 10 high-resolution English pedagogical diagrams for docs/DEVELOPER_GUIDE.md, USER_GUIDE.md, and README.md."""
import os
os.environ.setdefault("MPLCONFIGDIR", "/tmp/matplotlib_tin_docs")

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.patches import FancyBboxPatch, Polygon, Rectangle, Circle, Ellipse
import numpy as np

OUT_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "images")
os.makedirs(OUT_DIR, exist_ok=True)

plt.rcParams.update({
    "font.family": "DejaVu Sans",
    "axes.edgecolor": "#334155",
    "axes.linewidth": 1.0,
})


def fig1_dem_vs_tin():
    fig, axes = plt.subplots(1, 3, figsize=(15, 4.8))
    fig.patch.set_facecolor("white")

    # Panel 1: Regular DEM grid
    ax = axes[0]
    ax.set_title("1. Input DEM (Regular Grid)\n4,225 vertices, 8,192 fixed triangles", fontsize=10.5, fontweight="bold", pad=10)
    n = 9
    xs = np.linspace(0, 1, n)
    ys = np.linspace(0, 1, n)
    for i in range(n - 1):
        for j in range(n - 1):
            x0, x1 = xs[i], xs[i + 1]
            y0, y1 = ys[j], ys[j + 1]
            ax.plot([x0, x1, x1, x0, x0], [y0, y0, y1, y1, y0], color="#64748b", lw=0.7)
            ax.plot([x0, x1], [y0, y1], color="#94a3b8", lw=0.6)
    ax.fill_between([0, 0.55], 0, 1, color="#e0f2fe", alpha=0.45)
    ax.fill_between([0.55, 1.0], 0, 1, color="#fed7aa", alpha=0.45)
    ax.text(0.27, 0.5, "Flat plain\n(wasted\ntriangles)", ha="center", va="center", fontsize=8.5,
            bbox=dict(boxstyle="round,pad=0.3", fc="white", ec="#0284c7", alpha=0.9))
    ax.text(0.78, 0.5, "Mountain\n(steep relief)", ha="center", va="center", fontsize=8.5,
            bbox=dict(boxstyle="round,pad=0.3", fc="white", ec="#ea580c", alpha=0.9))
    ax.set_aspect("equal")
    ax.axis("off")

    # Panel 2: Adaptive TIN (RTIN)
    ax = axes[1]
    ax.set_title("2. Adaptive TIN Output (RTIN)\nMinimal triangles on plains, dense on peaks", fontsize=10.5, fontweight="bold", pad=10)
    ax.fill_between([0, 0.5], 0, 1, color="#e0f2fe", alpha=0.45)
    ax.fill_between([0.5, 1.0], 0, 1, color="#fed7aa", alpha=0.45)
    for tri in [[(0, 0), (0.5, 0), (0, 1)], [(0.5, 0), (0.5, 1), (0, 1)]]:
        ax.add_patch(Polygon(tri, fill=False, edgecolor="#0369a1", lw=1.4))
    rx = np.linspace(0.5, 1.0, 5)
    ry = np.linspace(0.0, 1.0, 9)
    for i in range(len(rx) - 1):
        for j in range(len(ry) - 1):
            x0, x1 = rx[i], rx[i + 1]
            y0, y1 = ry[j], ry[j + 1]
            ax.plot([x0, x1, x1, x0, x0], [y0, y0, y1, y1, y0], color="#c2410c", lw=0.8)
            ax.plot([x0, x1], [y0, y1], color="#ea580c", lw=0.7)
    ax.text(0.25, 0.5, "2 large triangles\n(0 m error!)", ha="center", va="center", fontsize=8.5,
            bbox=dict(boxstyle="round,pad=0.3", fc="white", ec="#0284c7", alpha=0.95))
    ax.text(0.75, 0.5, "Fine triangles\n(error <= E_tile)", ha="center", va="center", fontsize=8.5,
            bbox=dict(boxstyle="round,pad=0.3", fc="white", ec="#c2410c", alpha=0.95))
    ax.set_aspect("equal")
    ax.axis("off")

    # Panel 3: Multi-resolution Pyramid (TMS)
    ax = axes[2]
    ax.set_title("3. Cesium Geodetic Pyramid (TMS)\nProgressive streaming by zoom level", fontsize=10.5, fontweight="bold", pad=10)
    ax.set_xlim(0, 10)
    ax.set_ylim(0, 10)
    levels = [
        (7.5, 3.4, 1.4, "Zoom 0: 2 root tiles (Full Globe)", "#dbeafe", "#1d4ed8"),
        (5.2, 5.6, 1.4, "Zoom z-1: 1 parent (4 children reduced)", "#dcfce7", "#15803d"),
        (2.8, 7.8, 1.6, "Zoom z_max: 65x65 high-res tiles\n(z=14: 25 m | z=16: 5 m | z=18: 1 m)", "#fef3c7", "#b45309"),
    ]
    for y, w, h, label, fc, ec in levels:
        x = 5 - w / 2
        ax.add_patch(FancyBboxPatch((x, y), w, h, boxstyle="round,pad=0.15", fc=fc, ec=ec, lw=1.6))
        ax.text(5, y + h / 2, label, ha="center", va="center", fontsize=8.2, color="#0f172a")
    ax.annotate("", xy=(5, 7.35), xytext=(5, 6.75), arrowprops=dict(arrowstyle="->", lw=2, color="#334155"))
    ax.annotate("", xy=(5, 5.05), xytext=(5, 4.55), arrowprops=dict(arrowstyle="->", lw=2, color="#334155"))
    ax.text(5, 1.0, "BOTTOM-UP Streaming Construction\n100% in GPU VRAM (pyramid_reduce.wgsl)", ha="center", va="center",
            fontsize=8.3, fontweight="bold", color="#0f172a",
            bbox=dict(boxstyle="round,pad=0.3", fc="#f1f5f9", ec="#475569"))
    ax.axis("off")

    plt.tight_layout()
    plt.savefig(os.path.join(OUT_DIR, "01_dem_vers_tin.png"), dpi=160, bbox_inches="tight")
    plt.close()


def fig2_derivatives():
    fig, axes = plt.subplots(3, 1, figsize=(12, 7.5), sharex=True)
    fig.patch.set_facecolor("white")

    x = np.linspace(0, 64, 65)
    h = np.zeros_like(x)
    for i, xi in enumerate(x):
        if xi <= 18:
            h[i] = 100.0
        elif xi <= 40:
            h[i] = 100.0 + 18.0 * (xi - 18.0)
        elif xi <= 47:
            h[i] = 496.0 + 45.0 * (xi - 40.0)
        elif xi <= 54:
            h[i] = 811.0 - 90.0 * (xi - 47.0)
        else:
            h[i] = 181.0

    d1 = np.abs(np.gradient(h))
    d2 = np.zeros_like(h)
    d2[1:-1] = np.abs(h[1:-1] - 0.5 * (h[:-2] + h[2:]))

    ax = axes[0]
    ax.plot(x, h, color="#0f172a", lw=2.5, label="True elevation H(x)")
    ax.fill_between(x, 0, h, color="#cbd5e1", alpha=0.4)
    key_pts = [0, 18, 40, 47, 54, 64]
    ax.scatter(key_pts, h[key_pts], color="#dc2626", s=65, zorder=5, label="Only truly necessary vertices (slope breaks)")
    ax.set_ylabel("Elevation (m)", fontsize=10, fontweight="bold")
    ax.set_title("Why 2nd-Order Curvature (Slope Break) Beats 1st-Order Slope (features_d2.wgsl)", fontsize=12, fontweight="bold", pad=10)
    ax.text(9, 210, "Flat plateau", ha="center", fontsize=9, color="#334155")
    ax.text(29, 360, "Planar tilted slope\n(1 single segment suffices!)", ha="center", fontsize=9, color="#0369a1", fontweight="bold")
    ax.text(47, 860, "Sharp ridge", ha="center", fontsize=9, color="#b91c1c", fontweight="bold")
    ax.legend(loc="upper left", fontsize=8.5)
    ax.grid(True, alpha=0.3)

    ax = axes[1]
    ax.bar(x, d1, width=0.8, color="#f97316", alpha=0.75)
    ax.axhline(10.0, color="#dc2626", ls="--", lw=1.2, label="Slope threshold")
    ax.axvspan(18, 40, color="#fee2e2", alpha=0.5)
    ax.text(29, 55, "PITFALL: 1st derivative stays high across the entire uniform slope\n-> wrongly forces ALL redundant vertices along the ramp!",
            ha="center", va="center", fontsize=9, color="#991b1b", fontweight="bold",
            bbox=dict(boxstyle="round,pad=0.3", fc="white", ec="#dc2626"))
    ax.set_ylabel("|1st Deriv|\n(slope)", fontsize=10, fontweight="bold")
    ax.legend(loc="upper left", fontsize=8.5)
    ax.grid(True, alpha=0.3)

    ax = axes[2]
    ax.bar(x, d2, width=0.8, color="#16a34a", alpha=0.85)
    ax.axhline(5.0, color="#15803d", ls="--", lw=1.2, label="Threshold feature_d2_abs (+ 0.5*max_error guard)")
    ax.axvspan(18, 40, color="#dcfce7", alpha=0.5)
    ax.text(29, 35, "WINNER: 2nd derivative = 0 on both flat ground AND planar slopes!\n-> Only genuine breaks (x = 18, 40, 47, 54) survive 3x3 NMS",
            ha="center", va="center", fontsize=9, color="#166534", fontweight="bold",
            bbox=dict(boxstyle="round,pad=0.3", fc="white", ec="#16a34a"))
    ax.set_ylabel("|2nd Deriv|\n|H - avg(nbrs)|", fontsize=10, fontweight="bold")
    ax.set_xlabel("Tile grid position (0..64)", fontsize=10, fontweight="bold")
    ax.legend(loc="upper left", fontsize=8.5)
    ax.grid(True, alpha=0.3)

    plt.tight_layout()
    plt.savefig(os.path.join(OUT_DIR, "02_derivee_1_vs_2.png"), dpi=160, bbox_inches="tight")
    plt.close()


def fig3_rtin_bisection():
    fig, axes = plt.subplots(1, 4, figsize=(15.5, 4.2))
    fig.patch.set_facecolor("white")

    def draw_tri(ax, a, b, c, fc="#e0f2fe", ec="#0369a1", lw=1.4):
        ax.add_patch(Polygon([a, b, c], facecolor=fc, edgecolor=ec, lw=lw))

    ax = axes[0]
    ax.set_title("Level 0 (2 triangles)\nDiagonal Hypotenuse", fontsize=10, fontweight="bold")
    draw_tri(ax, (1, 1), (0, 0), (1, 0), "#dbeafe", "#1d4ed8")
    draw_tri(ax, (0, 0), (1, 1), (0, 1), "#e0f2fe", "#0369a1")
    ax.scatter([0.5], [0.5], color="#dc2626", s=55, zorder=5)
    ax.text(0.54, 0.44, "m = (32,32)", fontsize=8.5, color="#b91c1c", fontweight="bold")
    ax.set_aspect("equal"); ax.set_xlim(-0.08, 1.08); ax.set_ylim(-0.08, 1.08); ax.axis("off")

    ax = axes[1]
    ax.set_title("Level 1 (4 triangles)\nSplit at Hypotenuse Midpoint", fontsize=10, fontweight="bold")
    for t in [((1, 0), (1, 1), (0.5, 0.5)), ((0, 0), (1, 0), (0.5, 0.5)),
              ((0, 1), (0, 0), (0.5, 0.5)), ((1, 1), (0, 1), (0.5, 0.5))]:
        draw_tri(ax, *t, "#dcfce7", "#15803d")
    ax.scatter([0.5, 0.5, 0, 1], [0, 1, 0.5, 0.5], color="#dc2626", s=40, zorder=5)
    ax.set_aspect("equal"); ax.set_xlim(-0.08, 1.08); ax.set_ylim(-0.08, 1.08); ax.axis("off")

    ax = axes[2]
    ax.set_title("Conformal Adaptive RTIN\n0 T-junctions (bottom-up error)", fontsize=10, fontweight="bold", color="#166534")
    draw_tri(ax, (0, 1), (0, 0), (0.5, 0.5), "#dcfce7", "#15803d")
    draw_tri(ax, (1, 1), (0, 1), (0.5, 0.5), "#dcfce7", "#15803d")
    draw_tri(ax, (0.5, 0.5), (0, 0), (0.5, 0), "#bbf7d0", "#15803d")
    draw_tri(ax, (1, 0), (0.5, 0.5), (0.5, 0), "#fef3c7", "#b45309")
    draw_tri(ax, (0.5, 0.5), (1, 0), (1, 0.5), "#fde68a", "#b45309")
    draw_tri(ax, (1, 1), (0.5, 0.5), (1, 0.5), "#dcfce7", "#15803d")
    draw_tri(ax, (0.5, 0), (1, 0), (0.75, 0.25), "#fed7aa", "#c2410c")
    draw_tri(ax, (0.5, 0.5), (0.5, 0), (0.75, 0.25), "#fed7aa", "#c2410c")
    draw_tri(ax, (1, 0.5), (0.5, 0.5), (0.75, 0.25), "#fed7aa", "#c2410c")
    draw_tri(ax, (1, 0), (1, 0.5), (0.75, 0.25), "#fed7aa", "#c2410c")
    ax.scatter([0.75], [0.25], color="#16a34a", s=55, zorder=6)
    ax.text(0.5, -0.07, "Both neighbors share\nthe exact same errors[m] -> split together", ha="center", va="top", fontsize=8, color="#166534")
    ax.set_aspect("equal"); ax.set_xlim(-0.08, 1.08); ax.set_ylim(-0.22, 1.08); ax.axis("off")

    ax = axes[3]
    ax.set_title("Counter-Example: T-JUNCTION\n(3D Terrain Crack — Forbidden!)", fontsize=10, fontweight="bold", color="#b91c1c")
    draw_tri(ax, (0, 0), (1, 0), (0, 1), "#fee2e2", "#dc2626", lw=1.6)
    draw_tri(ax, (1, 1), (0, 1), (0.5, 0.5), "#fecaca", "#dc2626", lw=1.6)
    draw_tri(ax, (1, 0), (1, 1), (0.5, 0.5), "#fecaca", "#dc2626", lw=1.6)
    ax.scatter([0.5], [0.5], color="#dc2626", s=80, zorder=6, marker="X")
    ax.annotate("Orphan vertex on\nunsplit edge\n= 3D CRACK!",
                xy=(0.5, 0.5), xytext=(0.12, 0.14),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.8),
                fontsize=7.8, color="#991b1b", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.25", fc="white", ec="#dc2626"))
    ax.set_aspect("equal"); ax.set_xlim(-0.08, 1.08); ax.set_ylim(-0.22, 1.08); ax.axis("off")

    plt.tight_layout()
    plt.savefig(os.path.join(OUT_DIR, "03_rtin_bisection.png"), dpi=160, bbox_inches="tight")
    plt.close()


def fig4_webgpu_architecture():
    fig, ax = plt.subplots(figsize=(14, 6.2))
    fig.patch.set_facecolor("white")
    ax.set_xlim(0, 14)
    ax.set_ylim(0, 6.5)
    ax.axis("off")

    ax.text(7, 6.15, "GPGPU WebGPU (wgpu / WGSL) Compute Pipeline in cesium-tiler-core",
            ha="center", va="center", fontsize=13, fontweight="bold", color="#0f172a")

    ax.add_patch(FancyBboxPatch((0.3, 1.0), 3.0, 4.6, boxstyle="round,pad=0.15", fc="#eff6ff", ec="#2563eb", lw=1.8))
    ax.text(1.8, 5.25, "CPU (RAM) — Input", ha="center", va="center", fontsize=10, fontweight="bold", color="#1e40af")
    ax.add_patch(FancyBboxPatch((0.55, 3.7), 2.5, 1.1, boxstyle="round,pad=0.1", fc="white", ec="#3b82f6"))
    ax.text(1.8, 4.25, "MultiZoneDemReader\n16x16 super-tile\n= 256 tiles (69x69 halo)", ha="center", va="center", fontsize=8.1)
    ax.add_patch(FancyBboxPatch((0.55, 1.4), 2.5, 1.7, boxstyle="round,pad=0.1", fc="white", ec="#3b82f6"))
    ax.text(1.8, 2.25, "64x64 Coarse PROJ\n+ WGS84 Geoid (N)\n+ Strict Morton Order\n(--workers / --low-priority)", ha="center", va="center", fontsize=8.0)

    ax.add_patch(FancyBboxPatch((3.9, 0.5), 6.2, 5.1, boxstyle="round,pad=0.15", fc="#ecfdf5", ec="#059669", lw=2.0))
    ax.text(7.0, 5.25, "GPU (VRAM) — Persistent GpuBatchPool (~154 MiB, double-buffered)", ha="center", va="center", fontsize=9.8, fontweight="bold", color="#065f46")

    shaders = [
        (4.15, 3.85, "Pass 1: features_d2.wgsl\n8-dir d2 + 0.5*E guard + 3x3 NMS", "#d1fae5"),
        (4.15, 2.65, "Pass 2: rtin_propagate.wgsl\n12 levels in Shared Mem (16.5 KiB)", "#a7f3d0"),
        (4.15, 1.45, "Pass 3: rtin_extract.wgsl\n28-bit BFS + Prefix-Sum + OctNormals", "#6ee7b7"),
    ]
    for x, y, txt, fc in shaders:
        ax.add_patch(FancyBboxPatch((x, y), 3.25, 0.9, boxstyle="round,pad=0.08", fc=fc, ec="#047857", lw=1.2))
        ax.text(x + 1.62, y + 0.45, txt, ha="center", va="center", fontsize=7.9, color="#064e3b", fontweight="bold")

    ax.annotate("", xy=(5.77, 3.82), xytext=(5.77, 3.60), arrowprops=dict(arrowstyle="<-", lw=1.5, color="#047857"))
    ax.annotate("", xy=(5.77, 2.62), xytext=(5.77, 2.40), arrowprops=dict(arrowstyle="<-", lw=1.5, color="#047857"))

    ax.add_patch(FancyBboxPatch((7.65, 2.65), 2.25, 2.1, boxstyle="round,pad=0.08", fc="white", ec="#059669", ls="--"))
    ax.text(8.77, 4.45, "GPU Parallelism", ha="center", va="center", fontsize=8.5, fontweight="bold", color="#065f46")
    ax.text(8.77, 3.55, "256 Workgroups\n(1 WG = 1 tile)\nx 64 threads each\n= 16,384 concurrent\nGPU threads!",
            ha="center", va="center", fontsize=7.9, color="#0f172a")

    ax.add_patch(FancyBboxPatch((7.65, 1.05), 2.25, 1.35, boxstyle="round,pad=0.08", fc="#fef3c7", ec="#d97706", lw=1.4))
    ax.text(8.77, 1.72, "Pass 4:\npyramid_reduce.wgsl\nVRAM Ping-Pong\n256->64->16->4->1",
            ha="center", va="center", fontsize=7.8, fontweight="bold", color="#92400e")

    ax.annotate("", xy=(7.62, 1.72), xytext=(7.45, 1.9), arrowprops=dict(arrowstyle="->", lw=1.5, color="#b45309"))
    ax.text(7.0, 0.68, "Zero PCIe round-trips across all 5 super-tile zoom levels (double-buffered out_sets[2])!", ha="center", fontsize=8.1, style="italic", color="#065f46")

    ax.add_patch(FancyBboxPatch((10.7, 1.0), 3.0, 4.6, boxstyle="round,pad=0.15", fc="#fdf2f8", ec="#db2777", lw=1.8))
    ax.text(12.2, 5.25, "CPU (Rayon) — Output", ha="center", va="center", fontsize=10, fontweight="bold", color="#9d174d")
    ax.add_patch(FancyBboxPatch((10.95, 3.5), 2.5, 1.3, boxstyle="round,pad=0.1", fc="white", ec="#ec4899"))
    ax.text(12.2, 4.15, "Binary Encoder\nZigZag + High-Water\n+ Watermask + libdeflate\n(Rayon parallel)", ha="center", va="center", fontsize=8.1)
    ax.add_patch(FancyBboxPatch((10.95, 1.4), 2.5, 1.6, boxstyle="round,pad=0.1", fc="white", ec="#ec4899"))
    ax.text(12.2, 2.2, "Async TileSink:\n• --format sqlite (16 KiB)\n• --format dir (.terrain)\n+ Ext 4 + layer.json", ha="center", va="center", fontsize=8.1)

    ax.annotate("", xy=(3.9, 4.25), xytext=(3.3, 4.25), arrowprops=dict(arrowstyle="->", lw=2.2, color="#1d4ed8"))
    ax.text(3.6, 4.6, "Upload\nH[69x69]", ha="center", fontsize=7.5, color="#1e40af")
    ax.annotate("", xy=(10.7, 4.15), xytext=(10.1, 4.15), arrowprops=dict(arrowstyle="->", lw=2.2, color="#be185d"))
    ax.text(10.4, 4.55, "Staging\nReadback", ha="center", fontsize=7.5, color="#9d174d")

    plt.tight_layout()
    plt.savefig(os.path.join(OUT_DIR, "04_webgpu_architecture.png"), dpi=160, bbox_inches="tight")
    plt.close()


def fig5_morton_fifo():
    fig, axes = plt.subplots(1, 2, figsize=(13.5, 5.0))
    fig.patch.set_facecolor("white")

    ax = axes[0]
    ax.set_title("Morton Z-Order Curve Traversal\nAll 4 children of a parent always finish consecutively", fontsize=10.5, fontweight="bold")
    def morton(x, y):
        res = 0
        for b in range(4):
            res |= ((x >> b) & 1) << (2 * b)
            res |= ((y >> b) & 1) << (2 * b + 1)
        return res

    pts = sorted([(x, y) for y in range(4) for x in range(4)], key=lambda p: morton(*p))
    for col, qx, qy in [("#dbeafe", 0, 0), ("#dcfce7", 2, 0), ("#fef3c7", 0, 2), ("#fce7f3", 2, 2)]:
        ax.add_patch(Rectangle((qx - 0.45, qy - 0.45), 1.9, 1.9, fc=col, ec="#64748b", lw=1.2, alpha=0.65))

    ax.plot([p[0] for p in pts], [p[1] for p in pts], color="#2563eb", lw=2.2, zorder=3)
    for idx, (x, y) in enumerate(pts):
        ax.add_patch(Circle((x, y), 0.22, fc="white", ec="#1d4ed8", lw=1.6, zorder=4))
        ax.text(x, y, str(idx), ha="center", va="center", fontsize=8.5, fontweight="bold", color="#0f172a", zorder=5)

    ax.text(-0.4, -0.75, "0->1->2->3 done => Parent (0,0) reduced & 4 children FREED immediately!",
            ha="left", fontsize=8.4, fontweight="bold", color="#1e40af")
    ax.set_xlim(-0.6, 3.6); ax.set_ylim(-1.0, 3.6); ax.set_aspect("equal"); ax.axis("off")

    ax = axes[1]
    ax.set_title("Constant O(log N) RAM & Crash-Safe Resume", fontsize=10.5, fontweight="bold")
    ax.set_xlim(0, 10); ax.set_ylim(0, 10); ax.axis("off")

    for y, txt, fc in [
        (7.8, "Level z_st - 1: <= 3 waiting slots (~105 KiB)", "#dbeafe"),
        (6.2, "Level z_st - 2: <= 3 waiting slots (~105 KiB)", "#dcfce7"),
        (4.6, "Level z_st - 3: <= 3 waiting slots (~105 KiB)", "#fef3c7"),
        (3.0, "... up to z = 0 (Globe): < 1 MiB PEAK AT NATIONAL SCALE!", "#f1f5f9"),
    ]:
        ax.add_patch(FancyBboxPatch((0.6, y), 8.8, 1.1, boxstyle="round,pad=0.1", fc=fc, ec="#475569", lw=1.3))
        ax.text(5.0, y + 0.55, txt, ha="center", va="center", fontsize=9, color="#0f172a")

    ax.add_patch(FancyBboxPatch((0.6, 0.5), 8.8, 1.9, boxstyle="round,pad=0.12", fc="#fef2f2", ec="#dc2626", lw=1.6))
    ax.text(5.0, 1.45,
            "Atomic Checkpoint .tin_checkpoint.bin (~300 KiB, flushed in < 1 ms)\n"
            "• Ctrl-C: finishes current super-tile, flushes SQLite, saves FIFO\n"
            "• --resume: resumes at next super-tile with ZERO recomputation!",
            ha="center", va="center", fontsize=8.4, color="#7f1d1d", fontweight="bold")

    plt.tight_layout()
    plt.savefig(os.path.join(OUT_DIR, "05_morton_fifo_pyramide.png"), dpi=160, bbox_inches="tight")
    plt.close()


def fig6_quantized_mesh_format():
    fig, ax = plt.subplots(figsize=(13.5, 5.2))
    fig.patch.set_facecolor("white")
    ax.set_xlim(0, 14)
    ax.set_ylim(0, 5.5)
    ax.axis("off")

    ax.text(7.0, 5.15, "Cesium quantized-mesh-1.0 Binary Layout (.terrain) & Zero-Dep Serving",
            ha="center", va="center", fontsize=12.5, fontweight="bold", color="#0f172a")

    blocks = [
        (0.3, 2.2, "1. Header\n(88 bytes)", "ECEF Center\nMin/Max Z\nBounding Sphere\nHorizon Occlusion", "#dbeafe", "#1d4ed8"),
        (2.7, 2.3, "2. Vertices\n(u, v, height)", "Quantized u16\n(0..32767)\nDelta + ZigZag\nEncoding", "#dcfce7", "#15803d"),
        (5.2, 2.2, "3. Triangles\n(CCW indices)", "First-Use\nVertex Reorder\nHigh-Water Mark\nEncoding", "#fef3c7", "#b45309"),
        (7.6, 2.1, "4. 4 Edges\n(W, S, E, N)", "Sorted border\nvertex indices\n-> CesiumJS\nTerrain Skirts", "#ffedd5", "#c2410c"),
        (9.9, 3.8, "5. Extensions + Gzip", "Ext 1: Oct-encoded ECEF normals (2 B/v)\nExt 2: Watermask (1 B or 256x256)\nExt 4: Subtree metadata availability\n+ Thread-local libdeflate gzip", "#fae8ff", "#9333ea"),
    ]
    for x, w, title, desc, fc, ec in blocks:
        ax.add_patch(FancyBboxPatch((x, 2.35), w, 2.3, boxstyle="round,pad=0.1", fc=fc, ec=ec, lw=1.5))
        ax.text(x + w / 2, 4.25, title, ha="center", va="center", fontsize=8.8, fontweight="bold", color="#0f172a")
        ax.text(x + w / 2, 3.15, desc, ha="center", va="center", fontsize=7.8, color="#1e293b")

    ax.add_patch(FancyBboxPatch((0.3, 0.4), 5.6, 1.35, boxstyle="round,pad=0.1", fc="#f1f5f9", ec="#475569", lw=1.5))
    ax.text(3.1, 1.08, "Single-File SQLite Archive (--format sqlite)\n16 KiB pages + WAL + WITHOUT ROWID (81 GiB full France 1 m)\n1 inode instead of 100M+ files!",
            ha="center", va="center", fontsize=8.1, color="#0f172a")

    ax.annotate("", xy=(6.45, 1.08), xytext=(5.95, 1.08), arrowprops=dict(arrowstyle="->", lw=2.2, color="#334155"))

    ax.add_patch(FancyBboxPatch((6.5, 0.4), 3.6, 1.35, boxstyle="round,pad=0.1", fc="#ecfdf5", ec="#059669", lw=1.5))
    ax.text(8.3, 1.08, "cesium-viewer / cesium-export\nZERO GDAL · ZERO system SQLite\nKeep-Alive Pool (7,280 req/s)\nor Static Export (42k tiles/s)",
            ha="center", va="center", fontsize=7.9, color="#065f46", fontweight="bold")

    ax.annotate("", xy=(10.65, 1.08), xytext=(10.15, 1.08), arrowprops=dict(arrowstyle="->", lw=2.2, color="#059669"))

    ax.add_patch(FancyBboxPatch((10.7, 0.4), 3.0, 1.35, boxstyle="round,pad=0.1", fc="#eff6ff", ec="#2563eb", lw=1.5))
    ax.text(12.2, 1.08, "CesiumJS 3D Globe\nTerrain + 3D Tiles 1.1\n+ Offline Imagery\n(100% Offline Ready)",
            ha="center", va="center", fontsize=8.1, color="#1e40af", fontweight="bold")

    plt.tight_layout()
    plt.savefig(os.path.join(OUT_DIR, "06_quantized_mesh_binaire.png"), dpi=160, bbox_inches="tight")
    plt.close()


def fig7_3dtiles_pipeline():
    fig, ax = plt.subplots(figsize=(14, 5.2))
    fig.patch.set_facecolor("white")
    ax.set_xlim(0, 14)
    ax.set_ylim(0, 5.4)
    ax.axis("off")

    ax.text(7.0, 5.05, "OGC 3D Tiles 1.1 Pipeline (tiles3d.rs — 49.9M Buildings in 28 min -> 20 GiB SQLite)",
            ha="center", va="center", fontsize=12.2, fontweight="bold", color="#0f172a")

    stages = [
        (0.3, 2.3, "1. OGR Ingest\n& Macro-Cells", "GPKG / GeoParquet\nFGB / SHP / GeoJSON\nMacro-cell z = 8\nStrict centroid owner\n(0 duplicates)", "#eff6ff", "#2563eb"),
        (2.9, 2.5, "2. Geoid & Schema\nVectorFieldMap", "h_WGS84 = H + N\nZ-sentinel filter\nProvider-neutral map:\nheight, levels, usage,\nmaterials, roof, year", "#ecfdf5", "#059669"),
        (5.7, 2.6, "3. Parallel Meshing\n(Rayon)", "Pure-Rust Earcut\n+ Courtyard Holes\nHipped/Gabled Roofs\n2.5 m Foundation Skirts\n3D Lattice Towers", "#fef3c7", "#d97706"),
        (8.6, 2.4, "4. Additive LOD\n(refine = ADD)", "z=12: Landmarks\nz=13: Major structs\nz=14: All buildings\nZero duplication\n--min-root-children\nauto-raises zoom", "#ffedd5", "#ea580c"),
        (11.3, 2.4, "5. glTF 2.0 (.glb)\n& Sub-Tilesets", "Local (dx, dz, -dy) f32\n+ ECEF 4x4 Transform\nEXT_mesh_features\nEXT_structural_metadata\nsub/10_x_y.json", "#fae8ff", "#9333ea"),
    ]
    for i, (x, w, title, desc, fc, ec) in enumerate(stages):
        ax.add_patch(FancyBboxPatch((x, 1.5), w, 3.0, boxstyle="round,pad=0.12", fc=fc, ec=ec, lw=1.6))
        ax.text(x + w / 2, 4.05, title, ha="center", va="center", fontsize=8.8, fontweight="bold", color="#0f172a")
        ax.text(x + w / 2, 2.55, desc, ha="center", va="center", fontsize=7.9, color="#1e293b")
        if i < len(stages) - 1:
            nx = stages[i + 1][0]
            ax.annotate("", xy=(nx - 0.04, 3.0), xytext=(x + w + 0.04, 3.0),
                        arrowprops=dict(arrowstyle="->", lw=2.0, color="#334155"))

    ax.add_patch(FancyBboxPatch((0.3, 0.35), 13.4, 0.8, boxstyle="round,pad=0.1", fc="#f1f5f9", ec="#475569", lw=1.3))
    ax.text(7.0, 0.75, "Output: Root tileset.json (~537 KiB for 50M features) + gzipped external sub/*.json + gzipped .glb tiles in SQLite (16 KiB WAL) or static dir",
            ha="center", va="center", fontsize=8.4, fontweight="bold", color="#0f172a")

    plt.tight_layout()
    plt.savefig(os.path.join(OUT_DIR, "07_3dtiles_pipeline.png"), dpi=160, bbox_inches="tight")
    plt.close()


def fig8_imagery_pipeline():
    fig, ax = plt.subplots(figsize=(14, 5.4))
    fig.patch.set_facecolor("white")
    ax.set_xlim(0, 14)
    ax.set_ylim(0, 5.6)
    ax.axis("off")

    ax.text(7.0, 5.25, "Streaming Orthoimagery Pyramid Pipeline (imagery.rs — WebP / JPEG / PNG MBTiles 1.3)",
            ha="center", va="center", fontsize=12.2, fontweight="bold", color="#0f172a")

    stages = [
        (0.3, 2.4, "1. -addalpha VRT\n(Flat Multi-CRS)", "GeoTIFF / COG / JP2\nAuto LA93 + UTM split\n-allow_projection_diff\nVirtual alpha band\n(ocean = 0)", "#eff6ff", "#2563eb"),
        (3.0, 2.5, "2. 32x32 Alpha\nPre-Probe (1 KiB)", "4-6 GDAL reader threads\nChecks band 4 first:\nAll 0 -> SKIP < 0.1 ms\n(6.8x faster, 0 JP2\ndecode on oceans!)", "#dcfce7", "#16a34a"),
        (5.8, 2.5, "3. Dual-Path\nResampling", "64-px OCTTransform\nReusable raw_buf\n• Opaque (99%): 0 div!\n• Edges: premul alpha\n(0 dark halos)", "#fef3c7", "#d97706"),
        (8.6, 2.4, "4. Morton FIFO\n& 2x2 Box Filter", "8x8 super-tiles\nInteger >> 2 fast path\n+ premul alpha edges\nConstant O(log N)\nRAM to z = 0", "#ffedd5", "#ea580c"),
        (11.3, 2.4, "5. SIMD /vsimem/\n& MBTiles 1.3", "GDAL WEBP/JPEG/PNG\nZero-alloc CStrings\nAsync SQLite Writer\nROWID + 4 KiB pages\n(~7.5% overhead!)", "#fae8ff", "#9333ea"),
    ]
    for i, (x, w, title, desc, fc, ec) in enumerate(stages):
        ax.add_patch(FancyBboxPatch((x, 1.55), w, 3.1, boxstyle="round,pad=0.12", fc=fc, ec=ec, lw=1.6))
        ax.text(x + w / 2, 4.18, title, ha="center", va="center", fontsize=8.8, fontweight="bold", color="#0f172a")
        ax.text(x + w / 2, 2.62, desc, ha="center", va="center", fontsize=7.8, color="#1e293b")
        if i < len(stages) - 1:
            nx = stages[i + 1][0]
            ax.annotate("", xy=(nx - 0.04, 3.1), xytext=(x + w + 0.04, 3.1),
                        arrowprops=dict(arrowstyle="->", lw=2.0, color="#334155"))

    ax.add_patch(FancyBboxPatch((0.3, 0.35), 13.4, 0.85, boxstyle="round,pad=0.1", fc="#f1f5f9", ec="#475569", lw=1.3))
    ax.text(7.0, 0.78, "Benchmarked on IGN BD ORTHO 50 cm JP2 (z=0..17, WebP q=80): 220 tiles/s · 34 MiB MBTiles for 31.6 MiB WebP (-37% vs WITHOUT ROWID 16 KiB)\nDirectly servable offline via `cesium-viewer --imagery` or unpacked via `cesium-export` (zero GDAL/SQLite dependencies)",
            ha="center", va="center", fontsize=8.1, fontweight="bold", color="#0f172a")

    plt.tight_layout()
    plt.savefig(os.path.join(OUT_DIR, "08_imagery_pipeline.png"), dpi=160, bbox_inches="tight")
    plt.close()


def fig9_glb_compression_and_drape():
    fig, axes = plt.subplots(1, 3, figsize=(15.5, 5.4), gridspec_kw={"width_ratios": [1.05, 1.15, 1.05]})
    fig.patch.set_facecolor("white")

    # Panel 1: Paris D075 footprint bars + per-vertex bytes
    ax = axes[0]
    ax.set_title("1. Paris D075 Footprint (564k Buildings)\nf32 -> KHR_mesh_quantization -> meshopt",
                 fontsize=10.2, fontweight="bold", pad=10)
    labels = ["meshopt\n(4.92 s)", "quantize\n(default)", "none\n(f32+u32)"]
    vals = [141, 169, 274]
    colors = ["#16a34a", "#0284c7", "#64748b"]
    bars = ax.barh(labels, vals, color=colors, height=0.52, edgecolor="#1e293b", lw=1.0)
    notes = ["141 MiB (-48.5%)", "169 MiB (-38.3%)", "274 MiB (baseline)"]
    for b, n in zip(bars, notes):
        ax.text(b.get_width() + 5, b.get_y() + b.get_height() / 2, n,
                va="center", ha="left", fontsize=8.5, fontweight="bold", color="#0f172a")
    ax.set_xlim(0, 395)
    ax.set_xlabel("PMTiles v3 Output Size (MiB)", fontsize=8.8)
    ax.grid(axis="x", linestyle="--", alpha=0.35)
    ax.spines["top"].set_visible(False)
    ax.spines["right"].set_visible(False)
    ax.text(0.5, -0.26, "Per-vertex attrs: f32 (24 B pos+nrm) -> u16+i8 (12 B) + delta entropy",
            transform=ax.transAxes, ha="center", va="center", fontsize=7.9,
            bbox=dict(boxstyle="round,pad=0.3", fc="#f1f5f9", ec="#475569"))

    # Panel 2: EXT_meshopt_compression two-buffer layout
    ax = axes[1]
    ax.set_title("2. EXT_meshopt_compression GlTF Layout\nReal BIN vs Virtual Fallback Buffer",
                 fontsize=10.2, fontweight="bold", pad=10)
    ax.set_xlim(0, 10)
    ax.set_ylim(0, 10)
    ax.add_patch(FancyBboxPatch((0.3, 5.2), 9.4, 4.1, boxstyle="round,pad=0.14", fc="#ecfdf5", ec="#16a34a", lw=1.6))
    ax.text(5.0, 8.85, "buffers[0] (Actual Disk/Network .glb BIN Chunk)", ha="center", va="center",
            fontsize=8.6, fontweight="bold", color="#14532d")
    segs = [
        (0.6, 2.7, "POSITION / NRM\nCOLOR / UV\n(Codec v0\nATTRIBUTES)", "#bbf7d0", "#15803d"),
        (3.6, 2.6, "Indices\n(Codec v1\nTRIANGLES,\nno stride)", "#dbeafe", "#1d4ed8"),
        (6.5, 2.9, "_FEATURE_ID_0\n+ Metadata\n(Uncompressed\nu16 stride=2)", "#fef3c7", "#b45309"),
    ]
    for sx, sw, txt, fc, ec in segs:
        ax.add_patch(FancyBboxPatch((sx, 5.55), sw, 2.75, boxstyle="round,pad=0.08", fc=fc, ec=ec, lw=1.2))
        ax.text(sx + sw / 2, 6.92, txt, ha="center", va="center", fontsize=7.4, color="#0f172a")

    ax.add_patch(FancyBboxPatch((0.3, 1.0), 9.4, 2.6, boxstyle="round,pad=0.14", fc="#f8fafc", ec="#475569", lw=1.4, linestyle="--"))
    ax.text(5.0, 2.8, "buffers[1] Virtual Fallback Descriptor (0 Bytes Stored!)",
            ha="center", va="center", fontsize=8.4, fontweight="bold", color="#0f172a")
    ax.text(5.0, 1.85,
            "{\"byteLength\": uncompressed_bytes,\n \"extensions\": {\"EXT_meshopt_compression\": {\"fallback\": true}}}\n"
            "CesiumJS allocates buffers[1] in RAM & decodes buffers[0] via WASM.",
            ha="center", va="center", fontsize=7.1, color="#334155")
    ax.annotate("", xy=(5.0, 3.75), xytext=(5.0, 5.05), arrowprops=dict(arrowstyle="->", lw=1.8, color="#15803d"))
    ax.text(6.6, 4.4, "WASM decode\ninto buffers[1]", ha="center", va="center", fontsize=7.5, color="#15803d", fontweight="bold")
    ax.axis("off")

    # Panel 3: Roof draping JPEG vs WebP vs KTX2 + unpack-meta-json
    ax = axes[2]
    ax.set_title("3. Roof Draping & Static PMTiles Meta\nDownload Size vs GPU VRAM Footprint",
                 fontsize=10.2, fontweight="bold", pad=10)
    ax.set_xlim(0, 10)
    ax.set_ylim(0, 10)
    rows = [
        (7.4, "--drape-format jpeg", "Core glTF baseline | Decompresses to 16 MiB RGBA8 in GPU VRAM", "#eff6ff", "#2563eb"),
        (5.1, "--drape-format webp", "EXT_texture_webp (~30% smaller HTTP) | 16 MiB RGBA8 in VRAM", "#ecfdf5", "#16a34a"),
        (2.8, "--drape-format ktx2", "KHR_texture_basisu (toktx/basisu) | 2-4 MiB INSIDE GPU VRAM!", "#fae8ff", "#9333ea"),
    ]
    for ry, title, desc, fc, ec in rows:
        ax.add_patch(FancyBboxPatch((0.3, ry), 9.4, 1.75, boxstyle="round,pad=0.1", fc=fc, ec=ec, lw=1.4))
        ax.text(5.0, ry + 1.25, title, ha="center", va="center", fontsize=8.6, fontweight="bold", color="#0f172a")
        ax.text(5.0, ry + 0.55, desc, ha="center", va="center", fontsize=7.4, color="#334155")
    ax.add_patch(FancyBboxPatch((0.3, 0.45), 9.4, 1.7, boxstyle="round,pad=0.1", fc="#fff7ed", ec="#ea580c", lw=1.4))
    ax.text(5.0, 1.55, "cesium-export --to-pmtiles --unpack-meta-json", ha="center", va="center",
            fontsize=8.2, fontweight="bold", color="#9a3412")
    ax.text(5.0, 0.9, "Unpacks <stem>_meta/{tileset.json,sub/*.json} + .shards.json\nZero-backend static hosting (GitHub Pages / S3 / R2)",
            ha="center", va="center", fontsize=7.3, color="#334155")
    ax.axis("off")

    plt.tight_layout()
    plt.savefig(os.path.join(OUT_DIR, "09_glb_compression_meshopt_drape.png"), dpi=160, bbox_inches="tight")
    plt.close()


def fig10_gaussian_splatting_pipeline():
    fig, axes = plt.subplots(1, 3, figsize=(15.5, 5.4))
    fig.patch.set_facecolor("white")

    # Panel 1: 3D Gaussian Splat anatomy + PLY conversions
    ax = axes[0]
    ax.set_title("1. Inside a 3D Gaussian Splat\n.ply Training Params -> KHR_gaussian_splatting",
                 fontsize=10.2, fontweight="bold", pad=10)
    ax.set_xlim(0, 10)
    ax.set_ylim(0, 10)
    splats = [
        (2.8, 6.6, 3.1, 1.25, 28, "#38bdf8", 0.55),
        (5.2, 6.0, 2.6, 1.05, -18, "#f97316", 0.50),
        (7.4, 6.6, 2.1, 1.65, 12, "#22c55e", 0.48),
    ]
    for sx, sy, w, h, ang, col, alp in splats:
        ax.add_patch(Ellipse((sx, sy), w, h, angle=ang, fc=col, ec="#0f172a", lw=1.1, alpha=alp))
        ax.plot(sx, sy, "o", color="#0f172a", ms=4)
    ax.annotate("", xy=(4.1, 7.3), xytext=(2.8, 6.6), arrowprops=dict(arrowstyle="->", lw=1.6, color="#0369a1"))
    ax.text(4.8, 8.65, "quat ROTATION [x,y,z,w]\n+ linear SCALE (sx,sy,sz)", ha="center", va="center",
            fontsize=7.5, fontweight="bold", color="#0f172a")
    ax.add_patch(FancyBboxPatch((0.3, 0.6), 9.4, 4.1, boxstyle="round,pad=0.12", fc="#f8fafc", ec="#475569", lw=1.4))
    ax.text(5.0, 4.15, "Streaming Normalization (ply.rs / io.rs)", ha="center", va="center",
            fontsize=8.6, fontweight="bold", color="#0f172a")
    conv = (
        "• log(scale_0..2)   -->  exp(s) linear positive SCALE\n"
        "• logit(opacity)     -->  sigmoid(o) linear [0, 1] OPACITY\n"
        "• rot (w, x, y, z)   -->  unit quaternion [x, y, z, w]\n"
        "• planar f_rest_*   -->  SH_DEGREE_{1..3} RGB bands\n• DC band          -->  SPZ colors block (bufferView 0) + COLOR_0 fallback\n"
        "• .spz (Niantic)   -->  decompressed into the same Splat"
    )
    ax.text(0.7, 2.15, conv, ha="left", va="center", fontsize=7.4, color="#1e293b", linespacing=1.45)
    ax.axis("off")

    # Panel 2: Curved WGS84 Earth ENU -> glTF Y-up tangent transform
    ax = axes[1]
    ax.set_title("2. Earth-Curvature-Safe Tile Frame\nENU Tangent [East, Up, -North] Transform",
                 fontsize=10.2, fontweight="bold", pad=10)
    ax.set_xlim(0, 10)
    ax.set_ylim(0, 10)
    arc_x = np.linspace(0.6, 9.4, 80)
    arc_y = 2.6 + 2.0 * np.cos((arc_x - 5.0) * 0.28)
    ax.plot(arc_x, arc_y, color="#0284c7", lw=2.8)
    ax.fill_between(arc_x, 0.5, arc_y, color="#e0f2fe", alpha=0.55)
    ax.text(5.0, 1.35, "Curved WGS84 Ellipsoid (ECEF)", ha="center", va="center",
            fontsize=8.3, fontweight="bold", color="#0369a1")
    # Tile tangent axes at center (5.0, 4.6)
    cx, cy = 5.0, 4.6
    ax.plot([2.2, 7.8], [cy, cy], "--", color="#475569", lw=1.2)
    ax.annotate("", xy=(7.4, cy), xytext=(cx, cy), arrowprops=dict(arrowstyle="->", lw=2.2, color="#dc2626"))
    ax.annotate("", xy=(cx, 7.6), xytext=(cx, cy), arrowprops=dict(arrowstyle="->", lw=2.2, color="#16a34a"))
    ax.annotate("", xy=(6.5, 3.6), xytext=(cx, cy), arrowprops=dict(arrowstyle="->", lw=2.2, color="#2563eb"))
    ax.text(7.6, cy + 0.15, "+X glTF = East", fontsize=7.8, fontweight="bold", color="#dc2626")
    ax.text(cx + 0.2, 7.5, "+Y glTF = Local Up", fontsize=7.8, fontweight="bold", color="#16a34a")
    ax.text(6.6, 2.95, "+Z glTF = -North", ha="center", fontsize=7.8, fontweight="bold", color="#1d4ed8")
    ax.add_patch(FancyBboxPatch((0.4, 8.2), 9.2, 1.35, boxstyle="round,pad=0.1", fc="#fefce8", ec="#ca8a04", lw=1.3))
    ax.text(5.0, 8.88, "Per-tile 4x4 transform + ecef_to_tile_yup_quat keeps ellipsoids\nand directional SH_DEGREE_1..3 lobes upright everywhere on Earth.",
            ha="center", va="center", fontsize=7.4, color="#1e293b")
    ax.axis("off")

    # Panel 3: Hierarchical REPLACE Voxel Clustering LOD
    ax = axes[2]
    ax.set_title("3. Voxel-Clustered REPLACE LODs\nSolid Silhouettes at Any Distance",
                 fontsize=10.2, fontweight="bold", pad=10)
    ax.set_xlim(0, 10)
    ax.set_ylim(0, 10)
    ax.add_patch(FancyBboxPatch((0.4, 5.4), 4.0, 3.6, boxstyle="round,pad=0.1", fc="#fff7ed", ec="#ea580c", lw=1.4))
    ax.text(2.4, 8.5, "Leaf Voxel (z = 18)", ha="center", va="center", fontsize=8.2, fontweight="bold")
    pts = [(1.4, 7.3, "#f97316"), (2.1, 6.7, "#fb923c"), (2.9, 7.5, "#ea580c"), (3.2, 6.4, "#f97316"), (1.8, 6.2, "#fdba74")]
    for px, py, pc in pts:
        ax.add_patch(Ellipse((px, py), 0.75, 0.45, angle=20, fc=pc, ec="#0f172a", lw=0.7, alpha=0.6))
    ax.text(2.4, 5.7, "5 fine child splats", ha="center", va="center", fontsize=7.3, color="#334155")

    ax.annotate("", xy=(5.5, 7.2), xytext=(4.55, 7.2), arrowprops=dict(arrowstyle="->", lw=2.2, color="#15803d"))

    ax.add_patch(FancyBboxPatch((5.6, 5.4), 4.0, 3.6, boxstyle="round,pad=0.1", fc="#ecfdf5", ec="#16a34a", lw=1.6))
    ax.text(7.6, 8.5, "Parent Voxel (z = 17)", ha="center", va="center", fontsize=8.2, fontweight="bold")
    ax.add_patch(Ellipse((7.6, 7.0), 2.5, 1.4, angle=15, fc="#22c55e", ec="#14532d", lw=1.3, alpha=0.8))
    ax.text(7.6, 5.7, "1 merged splat", ha="center", va="center", fontsize=7.3, fontweight="bold", color="#14532d")

    ax.add_patch(FancyBboxPatch((0.4, 0.6), 9.2, 4.1, boxstyle="round,pad=0.12", fc="#f1f5f9", ec="#475569", lw=1.4))
    ax.text(5.0, 4.15, "Importance-Weighted Aggregation (lod.rs)", ha="center", va="center",
            fontsize=8.4, fontweight="bold", color="#0f172a")
    lod_txt = (
        "• Weight w_i = opacity * cbrt(sx * sy * sz)\n"
        "• Merged alpha = 1 - prod(1 - alpha_i)  (no ghostly holes!)\n"
        "• Scale widens softly by cluster spread var_p\n"
        "• Bounded RAM: 64 ancestor disk shards + geometricError"
    )
    ax.text(0.8, 2.2, lod_txt, ha="left", va="center", fontsize=7.35, color="#1e293b", linespacing=1.45)
    ax.axis("off")

    plt.tight_layout()
    plt.savefig(os.path.join(OUT_DIR, "10_gaussian_splatting_pipeline.png"), dpi=160, bbox_inches="tight")
    plt.close()


if __name__ == "__main__":
    fig1_dem_vs_tin()
    fig2_derivatives()
    fig3_rtin_bisection()
    fig4_webgpu_architecture()
    fig5_morton_fifo()
    fig6_quantized_mesh_format()
    fig7_3dtiles_pipeline()
    fig8_imagery_pipeline()
    fig9_glb_compression_and_drape()
    fig10_gaussian_splatting_pipeline()
    print(f"Generated 10 English pedagogical diagrams in {OUT_DIR}")
