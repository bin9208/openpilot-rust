"""Wrap a 2024 comma supercombo (e.g. North Dakota) in the recurrent contract.

The 2024 supercombo (commaai/openpilot b9994c7c9 "North Dakota Model") keeps
every history at 20 Hz on the host: two consecutive frames, 100 desire pulses,
99 past hidden states and its own last 100 desired curvatures. drivingd's
recurrent path (Cheddar's contract) keeps history inside the graph instead, so
this wrapper moves the 2024 modeld.py bookkeeping into the ONNX:

  inputs   new_img [2,6,128,256] uint8 (road, wide: current frame)
           desire [8] (rising-edge pulse), traffic_convention [1,2],
           action_t [1,2] (lateral time is the 2024 steer_delay),
           v_ego [1,1]
  state    state_img_q [2,6,128,256] uint8   previous frame
           state_desire_q [100,9] float32     desire pulses + past curvature
           state_feat_q [99,512] float32      past hidden states
  output   outputs [1,N] fp16 in the current layout, next_state_* as above

Output conversion so the Rust parser stays unchanged:
  plan   5-hypothesis MHP (5 x 991) -> the most likely hypothesis (990),
         as parse_model_outputs.parse_mdn picks it in 2024
  meta   2024 layout (48) -> current layout (55); BRAKE_PRESS and the 0 s
         GAS_PRESS did not exist and read as logit -20 (probability ~0)
  desired_curvature  kept: drivingd steers with it, as 2024 controlsd did
lead (2-hypothesis MHP, 102) is already read by parse.rs.

Usage: wrap_legacy_supercombo.py SUPERCOMBO.onnx OUT.onnx --name NAME
"""
from __future__ import annotations

import argparse
import codecs
import pickle

import numpy as np
import onnx
from onnx import TensorProto, helper, numpy_helper

PLAN_MHP = 5
MISSING_LOGIT = -20.0
# Only these output heads are carried over (sim_pose is not read by drivingd
# but kept so the layout stays recognisable next to the 2024 one).
HEADS = ("lane_lines", "lane_lines_prob", "road_edges", "lead", "lead_prob", "desire_state", "desire_pred", "pose",
         "wide_from_device_euler", "sim_pose", "road_transform", "desired_curvature", "hidden_state")


def metadata(model: onnx.ModelProto) -> dict[str, str]:
    return {prop.key: prop.value for prop in model.metadata_props}


def dims(value: onnx.ValueInfoProto) -> list[int]:
    return [d.dim_value for d in value.type.tensor_type.shape.dim]


def fold_constants(model: onnx.ModelProto) -> int:
    """Constant nodes -> initializers of the same name and value.

    The offline exporter reads reshape/split/axes arguments only from source
    tensors (initializers); the 2024 graph carries them as Constant nodes.
    """
    keep, folded = [], 0
    for n in model.graph.node:
        if n.op_type != "Constant":
            keep.append(n)
            continue
        if [a.name for a in n.attribute] != ["value"]:
            raise ValueError(f"unsupported Constant form in {n.name}")
        tensor = onnx.TensorProto()
        tensor.CopyFrom(n.attribute[0].t)
        tensor.name = n.output[0]
        model.graph.initializer.append(tensor)
        folded += 1
    del model.graph.node[:]
    model.graph.node.extend(keep)
    return folded


def meta_index() -> np.ndarray:
    """Current meta position -> 2024 meta position (48 = missing)."""
    index = np.full(55, 48, np.int64)
    index[0] = 0  # engaged
    for t in range(5):  # 2, 4, 6, 8, 10 s: gas/brake disengage, steer override, hard brake 3/4/5
        for j in range(6):
            index[1 + 6 * t + j] = 1 + 7 * t + j
    for k in range(6):  # 0, 2, ..., 10 s
        if k:
            index[31 + 4 * k] = 7 + 7 * (k - 1)  # gas press (2024 has 2..10 s only)
        index[33 + 4 * k] = 36 + 2 * k  # left blinker
        index[34 + 4 * k] = 37 + 2 * k  # right blinker
    return index


def wrap(model: onnx.ModelProto, name: str) -> onnx.ModelProto:
    shapes = {value.name: dims(value) for value in model.graph.input}
    desire_n = shapes["desire"][1]
    history, feature = shapes["features_buffer"][1:]
    expected = {"input_imgs": [1, 12, 128, 256], "big_input_imgs": [1, 12, 128, 256], "desire": [1, desire_n, 8],
                "traffic_convention": [1, 2], "lateral_control_params": [1, 2],
                "prev_desired_curv": [1, desire_n, 1], "features_buffer": [1, history, feature]}
    if shapes != expected or desire_n != history + 1:
        raise ValueError(f"not a 2024 supercombo contract: {shapes}")
    meta = metadata(model)
    old = pickle.loads(codecs.decode(meta["output_slices"].encode(), "base64"))
    total = dims(model.graph.output[0])[1]
    old = {key: value.indices(total)[:2] for key, value in old.items()}
    plan_start, plan_stop = old["plan"]
    plan_width = (plan_stop - plan_start) // PLAN_MHP
    if plan_start != 0 or plan_width * PLAN_MHP != plan_stop - plan_start or old["meta"][1] - old["meta"][0] != 48:
        raise ValueError("unexpected 2024 plan/meta layout")
    hidden_start, hidden_stop = old["hidden_state"]
    if hidden_stop - hidden_start != feature or old["desired_curvature"][1] - old["desired_curvature"][0] != 2:
        raise ValueError("unexpected hidden state / desired curvature width")

    nd = onnx.compose.add_prefix(model, "nd/")
    folded = fold_constants(nd)
    fp16, f32, u8 = TensorProto.FLOAT16, TensorProto.FLOAT, TensorProto.UINT8
    init: list[onnx.TensorProto] = []

    def const(value, dtype=np.int64) -> str:
        tensor_name = f"c{len(init)}"
        init.append(numpy_helper.from_array(np.asarray(value, dtype), tensor_name))
        return tensor_name

    # Nodes feeding the 2024 graph come before it, nodes reading its output after.
    before: list[onnx.NodeProto] = []
    after: list[onnx.NodeProto] = []
    nodes = before

    def node(op: str, inputs: list[str], **attrs) -> str:
        out = f"n{len(before) + len(after)}_{op.lower()}"
        nodes.append(helper.make_node(op, inputs, [out], name=out, **attrs))
        return out

    def take(source: str, start: int, stop: int, axis: int) -> str:
        return node("Slice", [source, const([start]), const([stop]), const([axis])])

    def bind(source: str, target: str) -> None:
        nodes.append(helper.make_node("Identity", [source], [target], name=f"bind_{target.replace('/', '_')}"))

    # Images: previous then current frame, 0..255 as fp16 (2024 loadyuv).
    for camera, target in ((0, "nd/input_imgs"), (1, "nd/big_input_imgs")):
        pair = node("Concat", [node("Gather", ["state_img_q", const(camera)], axis=0),
                               node("Gather", ["new_img", const(camera)], axis=0)], axis=0)
        bind(node("Cast", [node("Reshape", [pair, const([1, 12, 128, 256])])], to=fp16), target)
    bind("new_img", "next_state_img_q")

    # Desire pulses: shift by one frame, newest last (modeld.py 2024).
    desire_hist = node("Concat", [take(take("state_desire_q", 1, desire_n, 0), 0, 8, 1),
                                  node("Reshape", ["desire", const([1, 8])])], axis=0)
    bind(node("Cast", [node("Reshape", [desire_hist, const([1, desire_n, 8])])], to=fp16), "nd/desire")
    past_curv = take("state_desire_q", 8, 9, 1)
    bind(node("Cast", [node("Reshape", [past_curv, const([1, desire_n, 1])])], to=fp16), "nd/prev_desired_curv")
    bind(node("Cast", [node("Reshape", ["state_feat_q", const([1, history, feature])])], to=fp16),
         "nd/features_buffer")
    bind(node("Cast", ["traffic_convention"], to=fp16), "nd/traffic_convention")
    lateral = node("Concat", ["v_ego", take("action_t", 0, 1, 1)], axis=1)
    bind(node("Cast", [lateral], to=fp16), "nd/lateral_control_params")

    out = "nd/outputs"
    nodes = after
    # Next states.
    hidden = node("Cast", [take(out, hidden_start, hidden_stop, 1)], to=f32)
    nodes.append(helper.make_node("Concat", [take("state_feat_q", 1, history, 0), hidden], ["next_state_feat_q"],
                                  axis=0, name="next_feat"))
    curv_start = old["desired_curvature"][0]
    curv = node("Cast", [take(out, curv_start, curv_start + 1, 1)], to=f32)
    next_curv = node("Concat", [take(past_curv, 1, desire_n, 0), curv], axis=0)
    nodes.append(helper.make_node("Concat", [desire_hist, next_curv], ["next_state_desire_q"], axis=1,
                                  name="next_desire"))

    # Plan: most likely of the five hypotheses (weight logit is the last value).
    hypotheses = node("Reshape", [take(out, plan_start, plan_stop, 1), const([PLAN_MHP, plan_width])])
    weights = node("Reshape", [take(hypotheses, plan_width - 1, plan_width, 1), const([PLAN_MHP])])
    best = node("ArgMax", [weights], axis=0, keepdims=1)
    chosen = take(node("Gather", [hypotheses, best], axis=0), 0, plan_width - 1, 1)
    heads = {"plan": chosen}
    # Meta: 2024 layout -> current layout.
    meta_old = node("Concat", [take(out, *old["meta"], 1), const([[MISSING_LOGIT]], np.float16)], axis=1)
    heads["meta"] = node("Gather", [meta_old, const(meta_index())], axis=1)
    for key in HEADS:
        heads[key] = take(out, *old[key], 1)

    order = ["plan", "lane_lines", "lane_lines_prob", "road_edges", "lead", "lead_prob", "desire_state", "meta",
             "desire_pred", "pose", "wide_from_device_euler", "sim_pose", "road_transform", "desired_curvature",
             "hidden_state"]
    widths = {"plan": plan_width - 1, "meta": 55, **{key: old[key][1] - old[key][0] for key in HEADS}}
    slices, position = {}, 0
    for key in order:
        slices[key] = slice(position, position + widths[key])
        position += widths[key]
    nodes.append(helper.make_node("Concat", [heads[key] for key in order], ["outputs"], axis=1, name="outputs"))

    inputs = [
        helper.make_tensor_value_info("new_img", u8, [2, 6, 128, 256]),
        helper.make_tensor_value_info("desire", f32, [8]),
        helper.make_tensor_value_info("traffic_convention", f32, [1, 2]),
        helper.make_tensor_value_info("action_t", f32, [1, 2]),
        helper.make_tensor_value_info("v_ego", f32, [1, 1]),
        helper.make_tensor_value_info("state_img_q", u8, [2, 6, 128, 256]),
        helper.make_tensor_value_info("state_desire_q", f32, [desire_n, 9]),
        helper.make_tensor_value_info("state_feat_q", f32, [history, feature]),
    ]
    outputs = [
        helper.make_tensor_value_info("outputs", fp16, [1, position]),
        helper.make_tensor_value_info("next_state_img_q", u8, [2, 6, 128, 256]),
        helper.make_tensor_value_info("next_state_desire_q", f32, [desire_n, 9]),
        helper.make_tensor_value_info("next_state_feat_q", f32, [history, feature]),
    ]
    graph = helper.make_graph(before + list(nd.graph.node) + after, name, inputs, outputs,
                              initializer=init + list(nd.graph.initializer))
    wrapped = helper.make_model(graph, producer_name="carrot-legacy-supercombo-wrapper",
                                opset_imports=list(model.opset_import))
    wrapped.ir_version = model.ir_version
    checkpoint = f"{name}:{meta.get('vision_model', '?')}+{meta.get('policy_model', '?')}"
    helper.set_model_props(wrapped, {
        "model_checkpoint": checkpoint,
        "output_slices": codecs.encode(pickle.dumps(slices), "base64").decode(),
    })
    onnx.checker.check_model(wrapped)
    print(f"wrapped {name}: outputs {total} -> {position}, history {history}, {folded} constants folded, "
          f"checkpoint {checkpoint}")
    return wrapped


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("model")
    parser.add_argument("output")
    parser.add_argument("--name", required=True)
    args = parser.parse_args()
    onnx.save(wrap(onnx.load(args.model), args.name), args.output)


if __name__ == "__main__":
    main()
