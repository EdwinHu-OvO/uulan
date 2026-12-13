#!/usr/bin/env python3
"""Summarize the last experimental HEVC session from the Mac host log."""
import argparse
import json
from pathlib import Path
from statistics import median, mean


def read_session(path):
    start = None
    rows = []
    active = False
    with path.open(encoding="utf-8") as stream:
        for line in stream:
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                continue  # a partial write while the host is running
            kind = event.get("event")
            if kind == "session_start":
                active = event.get("codec") in ("UHR1", "UHR2")
                if active:
                    start = event
                    rows = []
            elif kind == "session_end":
                active = False
            elif active and kind == "interval" and "host" in event:
                rows.append(event)
    return start, rows


def peak(rows, duration, count):
    """Fastest adjacent pair of complete ~500 ms samples, adjusted for timer drift."""
    rates = []
    for a, b in zip(rows, rows[1:]):
        da, db = duration(a), duration(b)
        if da > 0 and db > 0 and 0.90 <= da + db <= 1.10:
            rates.append((count(a) + count(b)) / (da + db))
    return max(rates, default=None)


def main():
    parser = argparse.ArgumentParser(description="汇总最近一次 HEVC 局部更新会话")
    default = Path.home() / "Library/Logs/uulan/telemetry.jsonl"
    parser.add_argument("log", nargs="?", type=Path, default=default)
    parser.add_argument("--start", type=float, default=0, help="从会话开始后第几秒起算")
    parser.add_argument("--seconds", type=float, help="截取多长时间，默认到会话末尾")
    args = parser.parse_args()
    try:
        start, rows = read_session(args.log)
    except OSError as exc:
        parser.error(str(exc))
    if not start or not rows:
        parser.error("未找到带采样记录的 UHR1 / UHR2 会话，请确认 Mac 主机日志和实际协商模式")
    lo = start["ts_ms"] + args.start * 1000
    hi = float("inf") if args.seconds is None else lo + args.seconds * 1000
    rows = [r for r in rows if lo < r["ts_ms"] <= hi]
    if not rows:
        parser.error("指定时间段没有采样")
    hosts = [r["host"] for r in rows]
    clients = [r["client"] for r in rows if r.get("client")]

    def total(key):
        return sum(h.get(key, 0) for h in hosts)

    print(f"HEVC 局部更新 {start['codec']} · {len(rows)} 个约 500 ms 采样区间")
    targets = [r.get('target_fps', start.get('target_fps', 0)) for r in rows]
    if start.get("uncapped"):
        print(f"不限帧  编码器标称 {start['negotiated_fps']} fps")
    else:
        print(f"目标帧率 {min(targets)}～{max(targets)} fps")
    if "sck_fps" in hosts[0]:
        print(f"显示标称 {hosts[-1].get('display_hz', 0)} Hz（未报告时为 60）  "
              f"SCK 完整帧 {mean(h['sck_fps'] for h in hosts):.1f} fps")
    updates = sum(total("uhr1_" + k) for k in ("full", "masked_full", "atlas", "inline", "moves_only"))
    seconds = len(rows) * 0.5
    print(f"进入处理 {total('cap_fps')/len(hosts):.1f} fps  "
          f"画面更新 {updates/seconds:.1f} fps  硬编 {total('enc_fps')/len(hosts):.1f} fps")
    if "sample_us" in hosts[0]:
        def duration(r):
            return r["host"].get("sample_us", 0) / 1e6

        peaks = []
        for name, key in [("SCK", "source_frames"), ("画面更新", "uhr_updates"), ("硬编", "encode_frames")]:
            value = peak(rows, duration, lambda r: r["host"][key])
            if value is not None:
                peaks.append(f"{name} {value:.1f}")
        presented = peak(rows, lambda r: (r.get("client") or {}).get("reports_ms", 0) / 1000,
                         lambda r: r["client"]["d_frames_rendered"])
        if presented is not None:
            peaks.append(f"呈现 {presented:.1f}")
        if peaks:
            print("各阶段约 1 秒峰值（fps）  " + "  ".join(peaks))
    sizes = {}
    for host in hosts:
        for pixels, count in host.get("uhr_atlas_sizes", {}).items():
            sizes[int(pixels)] = sizes.get(int(pixels), 0) + count
    if sizes:
        dims = [(256,192),(512,384),(768,512),(1024,768),(1536,1024),(2048,1536),(2560,2048),(320,192)]
        labels = {w*h: f"{w}×{h}" for w,h in dims}
        print("硬编小图  " + "  ".join(f"{labels.get(n,n)} {sizes[n]} 次" for n in sorted(sizes)))
    if updates:
        print(f"每次画面更新平均送硬编 {total('uhr1_hevc_pixels')/updates:,.0f} 像素")
    print("  ".join(f"{name} {total('uhr1_' + key)}" for name, key in [
        ("完整画面", "full"), ("整帧局部覆盖", "masked_full"), ("小图", "atlas"),
        ("直接传像素", "inline"), ("纯移动", "moves_only")]))
    canvas = total("uhr1_canvas_pixels")
    if canvas:
        ratio = total("uhr1_hevc_pixels") / canvas
        print(f"编码像素占比 {ratio:.1%}（含静止采样）")
    print(f"平均发送 {mean(h.get('send_kbps', 0) for h in hosts) / 1000:.2f} Mbit/s")
    print(f"静止跳过 {total('desktop_unchanged')}  编码前被新帧替换 {total('enc_superseded')}")
    for name, key in [("分区", "desktop_prepare"), ("等待编码", "enc_queue"),
                      ("编码", "encode"), ("等待发送", "send_queue")]:
        values = [h[key + "_p95_us"] for h in hosts if h.get(key + "_p95_us", 0) > 0]
        if values:
            print(f"{name}耗时（非零区间 p95 的中位数） {median(values)/1000:.3f} ms")
    if clients:
        print(f"接收约 {sum(c.get('d_frames_rx', 0) for c in clients)/seconds:.1f} fps  "
              f"呈现约 {sum(c.get('d_frames_rendered', 0) for c in clients)/seconds:.1f} fps  "
              f"网络丢帧 {sum(c.get('d_drops_net', 0) for c in clients)}  "
              f"解码丢帧 {sum(c.get('d_drops_decode', 0) for c in clients)}")
        for name, key in [("接收队列", "queue"), ("解码合成", "decode"), ("呈现", "present")]:
            values = [c[key + "_p95_us"] for c in clients if c.get(key + "_p95_us", 0) > 0]
            if values:
                print(f"{name}耗时（非零区间 p95 的中位数） {median(values)/1000:.3f} ms")
    valid = [c["e2e_p95_us"] for c in clients if c.get("clock_valid") and c.get("e2e_p95_us", 0) > 0]
    if valid:
        print(f"端到端耗时（时钟有效区间 p95 的中位数） {median(valid)/1000:.3f} ms")
    else:
        print("没有时钟有效的端到端时延样本")


if __name__ == "__main__":
    main()
