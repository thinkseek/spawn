#!/usr/bin/env python3
"""Fail-closed Layer-2 acceptance validation for run telemetry.

The input is one JSON object.  The five boolean gate entries in the verdict
map correspond to the five Layer-2 acceptance gates; metric validation errors
also make the overall verdict fail without adding a sixth gate.

Only the Python standard library is used, and the program is safe to run with
``python3 -I``.  Input values are never echoed in error messages.
"""

from __future__ import annotations

import argparse
import json
import math
import sys
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple, Union

MAX_INPUT_BYTES = 4 * 1024 * 1024
TICK_P99_LIMIT_MS = 1000.0
HEALTHY_IDLE_STATES = frozenset({"idle", "healthy_idle"})
HEALTHY_ACTIVE_STATES = frozenset(
    {
        "active",
        "running",
        "working",
        "healthy",
        "ok",
        "busy",
        "converging",
        "completed",
        "done",
    }
)

GATE_IDS = (
    "zero_human_interventions",
    "zero_resident_missing",
    "fission_merge_convergence",
    "controller_tick_latency",
    "zero_stuck_healthy_idle",
)

MISSING = object()


class InputError(Exception):
    """An input or command-line error that can be reported without raw data."""


class DuplicateKeyError(ValueError):
    pass


def reject_constant(_value: str) -> None:
    raise ValueError("non-finite JSON number")


def reject_duplicate_keys(pairs: Sequence[Tuple[str, Any]]) -> Dict[str, Any]:
    result: Dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise DuplicateKeyError()
        result[key] = value
    return result


def empty_metrics() -> Dict[str, Optional[float]]:
    return {
        "landings_per_hour": None,
        "usd_per_objective": None,
        "tick_p99_ms": None,
    }


def failure_verdict(errors: List[str]) -> Dict[str, Any]:
    return {
        "verdict": "FAIL",
        "status": "fail",
        "ok": False,
        "passed": False,
        "gates": {gate: False for gate in GATE_IDS},
        "metrics": empty_metrics(),
        "metrics_valid": False,
        "errors": errors,
    }


class Validator:
    def __init__(
        self,
        data: Dict[str, Any],
        outer: Optional[Dict[str, Any]] = None,
    ) -> None:
        self.data = data
        self.outer = outer
        self.gate_ok = {gate: True for gate in GATE_IDS}
        self.gate_errors = {gate: [] for gate in GATE_IDS}
        self.errors: List[str] = []
        self.metrics = empty_metrics()
        self.metrics_valid = True

    def fail(self, gate: Optional[str], message: str) -> None:
        self.errors.append(message)
        if gate is None:
            self.metrics_valid = False
        else:
            self.gate_ok[gate] = False
            self.gate_errors[gate].append(message)

    def find(self, names: Sequence[str]) -> Tuple[Any, str]:
        for name in names:
            if name in self.data:
                return self.data[name], name
        return MISSING, names[0]

    def number(
        self,
        gate: Optional[str],
        names: Sequence[str],
        *,
        minimum: Union[int, float] = 0.0,
        strict_minimum: bool = False,
        integer: bool = False,
    ) -> Tuple[Optional[Union[int, float]], Optional[str]]:
        value, name = self.find(names)
        if value is MISSING:
            self.fail(gate, f"{names[0]}: missing required field")
            return None, name
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            self.fail(gate, f"{name}: must be a JSON number")
            return None, name
        if integer:
            if isinstance(value, float):
                if not math.isfinite(value) or not value.is_integer():
                    self.fail(gate, f"{name}: must be a finite integer")
                    return None, name
                numeric: Union[int, float] = int(value)
            else:
                numeric = value
        else:
            try:
                numeric = float(value)
            except (OverflowError, ValueError):
                self.fail(gate, f"{name}: must be a finite number")
                return None, name
            if not math.isfinite(numeric):
                self.fail(gate, f"{name}: must be a finite number")
                return None, name
        if numeric < minimum or (strict_minimum and numeric == minimum):
            comparator = ">" if strict_minimum else ">="
            self.fail(gate, f"{name}: must be {comparator} {minimum:g}")
            return None, name
        return numeric, name

    def boolean(
        self, gate: Optional[str], names: Sequence[str]
    ) -> Tuple[Optional[bool], Optional[str]]:
        value, name = self.find(names)
        if value is MISSING:
            self.fail(gate, f"{names[0]}: missing required field")
            return None, name
        if not isinstance(value, bool):
            self.fail(gate, f"{name}: must be a JSON boolean")
            return None, name
        return value, name

    def validate_human(self) -> None:
        gate = "zero_human_interventions"
        value, _ = self.number(
            gate, ("human_interventions",), integer=True
        )
        if value is not None and value != 0:
            self.fail(gate, "human_interventions: expected 0")

    def validate_residents(self) -> None:
        gate = "zero_resident_missing"
        value, _ = self.number(
            gate, ("resident_missing_count",), integer=True
        )
        if value is not None and value != 0:
            self.fail(gate, "resident_missing_count: expected 0")

    def validate_fission(self) -> None:
        gate = "fission_merge_convergence"
        split, _ = self.number(gate, ("split_count",), integer=True)
        merged, _ = self.number(gate, ("merged_children",), integer=True)
        expected, _ = self.number(
            gate, ("expected_children",), minimum=1, integer=True
        )
        green, _ = self.boolean(gate, ("all_domains_green",))

        if split is not None and split < 1:
            self.fail(gate, "split_count: expected at least 1")
        if merged is not None and expected is not None and merged != expected:
            self.fail(
                gate,
                "merged_children: must equal expected_children",
            )
        if green is False:
            self.fail(gate, "all_domains_green: expected true")

    def percentile_p99(self, samples: List[Any]) -> Optional[float]:
        gate = "controller_tick_latency"
        if not samples:
            self.fail(gate, "tick_latencies_ms: must be a non-empty array")
            return None
        values: List[float] = []
        for index, sample in enumerate(samples):
            if isinstance(sample, bool) or not isinstance(sample, (int, float)):
                self.fail(gate, f"tick_latencies_ms[{index}]: must be a number")
                continue
            try:
                numeric = float(sample)
            except (OverflowError, ValueError):
                self.fail(gate, f"tick_latencies_ms[{index}]: must be finite")
                continue
            if not math.isfinite(numeric) or numeric < 0:
                self.fail(
                    gate,
                    f"tick_latencies_ms[{index}]: must be finite and non-negative",
                )
                continue
            values.append(numeric)
        if len(values) != len(samples) or not values:
            return None
        values.sort()
        # Nearest-rank percentile: ceil(0.99 * N), one-based rank.
        rank = max(1, int(math.ceil(0.99 * len(values))))
        return values[rank - 1]

    def validate_tick(self) -> None:
        gate = "controller_tick_latency"
        samples_value, samples_name = self.find(
            ("tick_latencies_ms", "tick_samples_ms")
        )
        samples_p99: Optional[float] = None
        if samples_value is not MISSING:
            if not isinstance(samples_value, list):
                self.fail(gate, f"{samples_name}: must be an array")
            else:
                samples_p99 = self.percentile_p99(samples_value)

        direct, _ = self.number(
            gate, ("tick_p99_ms",), minimum=0.0
        ) if "tick_p99_ms" in self.data else (None, None)

        if direct is not None and samples_p99 is not None:
            tolerance = 1e-6 * max(1.0, abs(samples_p99))
            if abs(direct - samples_p99) > tolerance:
                self.fail(
                    gate,
                    "tick_p99_ms: conflicts with computed sample p99",
                )
            effective = max(direct, samples_p99)
            self.metrics["tick_p99_ms"] = effective
            if direct >= TICK_P99_LIMIT_MS or samples_p99 >= TICK_P99_LIMIT_MS:
                self.fail(gate, "tick_p99_ms: expected p99 < 1000.0 ms")
        elif direct is not None:
            self.metrics["tick_p99_ms"] = direct
            if direct >= TICK_P99_LIMIT_MS:
                self.fail(gate, "tick_p99_ms: expected p99 < 1000.0 ms")
        elif samples_p99 is not None:
            if "tick_p99_ms" not in self.data:
                self.metrics["tick_p99_ms"] = samples_p99
            if samples_p99 >= TICK_P99_LIMIT_MS:
                self.fail(gate, "tick_p99_ms: expected p99 < 1000.0 ms")
        elif "tick_p99_ms" not in self.data and samples_value is MISSING:
            self.fail(
                gate,
                "tick_p99_ms: missing required field "
                "(or provide tick_latencies_ms)",
            )

    def idle_details(self) -> Tuple[Any, Any, Any, str]:
        """Return state, healthy, allowed, and a source label.

        The canonical representation is top-level ``controller_state`` plus
        ``idle_healthy`` and optional ``idle_allowed``.  Nested ``idle`` and
        ``idle_state`` objects are accepted for status-endpoint adapters.
        """
        state, state_name = self.find(
            ("controller_state", "run_state", "state")
        )
        healthy, _ = self.find(("idle_healthy", "healthy_idle", "idle_ok"))
        allowed, _ = self.find(("idle_allowed", "idle_is_allowed"))
        source = "controller_state"

        idle_value = self.data.get("idle", MISSING)
        idle_state_value = self.data.get("idle_state", MISSING)

        if state is MISSING and isinstance(idle_value, dict):
            state = idle_value.get("state", idle_value.get("kind", MISSING))
            state_name = "idle.state"
            source = "idle"
        if state is MISSING and isinstance(idle_state_value, dict):
            state = idle_state_value.get(
                "state", idle_state_value.get("kind", MISSING)
            )
            state_name = "idle_state.state"
            source = "idle_state"

        if healthy is MISSING:
            for container in (idle_value, idle_state_value):
                if isinstance(container, dict):
                    healthy = container.get(
                        "idle_healthy",
                        container.get("healthy", container.get("ok", MISSING)),
                    )
                    if healthy is not MISSING:
                        break
        if allowed is MISSING:
            for container in (idle_value, idle_state_value):
                if isinstance(container, dict):
                    allowed = container.get(
                        "idle_allowed", container.get("allowed", MISSING)
                    )
                    if allowed is not MISSING:
                        break

        if state is MISSING and isinstance(idle_value, bool):
            state = "idle" if idle_value else "active"
            state_name = "idle"
            source = "idle"
        if state is MISSING and isinstance(idle_state_value, str):
            state = idle_state_value
            state_name = "idle_state"
            source = "idle_state"
            if idle_state_value.strip().lower() in {"healthy", "ok", "healthy_idle"}:
                state = "idle"
                if healthy is MISSING:
                    healthy = True
        if state is MISSING and isinstance(idle_value, str):
            state = idle_value
            state_name = "idle"
            source = "idle"

        if healthy is MISSING and "healthy" in self.data:
            healthy = self.data["healthy"]
        if state is MISSING:
            supervisor = self.data.get("supervisor")
            if isinstance(supervisor, dict) and isinstance(
                supervisor.get("state"), dict
            ):
                state = supervisor["state"].get("kind", MISSING)
                state_name = "supervisor.state.kind"
                source = "supervisor"
        if state is MISSING and self.outer is not None:
            sup = self.outer.get("supervisor")
            if isinstance(sup, dict) and isinstance(sup.get("state"), dict):
                state = sup["state"].get("kind", MISSING)
                state_name = "supervisor.state.kind"
                source = "outer_supervisor"

        return state, healthy, allowed, f"{source}:{state_name}"

    def _validate_supervisor_entry(
        self, gate: str, supervisor: Any, label: str
    ) -> None:
        if supervisor is MISSING:
            return
        if not isinstance(supervisor, dict):
            self.fail(gate, f"{label}: must be a JSON object")
            return
        sup_state = supervisor.get("state", MISSING)
        if sup_state is MISSING:
            return
        if not isinstance(sup_state, dict):
            self.fail(gate, f"{label}.state: must be a JSON object")
            return
        if "kind" not in sup_state:
            return
        sup_kind = sup_state.get("kind")
        if not isinstance(sup_kind, str) or not sup_kind.strip():
            self.fail(gate, f"{label}.state.kind: must be a non-empty string")
            return
        sup_norm = sup_kind.strip().lower().replace("-", "_")
        if (
            sup_norm not in HEALTHY_IDLE_STATES
            and sup_norm not in HEALTHY_ACTIVE_STATES
        ):
            self.fail(gate, f"{label}.state.kind: unhealthy controller state")

    @staticmethod
    def _normalize_state(value: str) -> str:
        return value.strip().lower().replace("-", "_")

    def _validate_outer_idle_object(
        self, gate: str, label: str, value: Any
    ) -> None:
        """Validate one outer ``idle``/``idle_state`` adapter value.

        Status collectors wrap the run record and may report the controller
        state as an object (``{"state": "idle", "healthy": true}``, with
        ``kind``/``healthy``/``ok``/``allowed`` aliases), as a bare boolean
        (``true`` = idle, ``false`` = active) or as a state string. Every
        form is checked with the same fail-closed rules as the flat outer
        keys, so a contradictory envelope such as
        ``{"idle": {"state": "idle", "healthy": false}, "telemetry": ...}``
        cannot pass ``zero_stuck_healthy_idle`` on healthy wrapped
        telemetry.
        """
        if value is MISSING:
            return
        if isinstance(value, dict):
            state = value.get("state", value.get("kind", MISSING))
            if state is not MISSING:
                if not isinstance(state, str) or not state.strip():
                    self.fail(gate, f"{label}.state: must be a non-empty string")
                else:
                    normalized = self._normalize_state(state)
                    if (
                        normalized not in HEALTHY_IDLE_STATES
                        and normalized not in HEALTHY_ACTIVE_STATES
                    ):
                        self.fail(gate, f"{label}.state: unhealthy controller state")
            for field in ("idle_healthy", "healthy_idle", "idle_ok", "healthy", "ok"):
                if field in value:
                    health = value[field]
                    if not isinstance(health, bool) or health is not True:
                        self.fail(gate, f"{label}.{field}: must be true when reported")
            for field in ("idle_allowed", "idle_is_allowed", "allowed"):
                if field in value:
                    allowed = value[field]
                    if not isinstance(allowed, bool) or allowed is not True:
                        self.fail(gate, f"{label}.{field}: must be true when reported")
            return
        if isinstance(value, bool):
            # Bare shorthand: true means idle, false means active; the form
            # carries no health or allowance evidence of its own.
            return
        if isinstance(value, str):
            if not value.strip():
                self.fail(gate, f"{label}: must be a non-empty state string")
                return
            normalized = self._normalize_state(value)
            if (
                normalized not in HEALTHY_IDLE_STATES
                and normalized not in HEALTHY_ACTIVE_STATES
            ):
                self.fail(gate, f"{label}: unhealthy controller state")
            return
        self.fail(gate, f"{label}: must be an object, boolean, or state string")

    def _validate_outer_idle_fields(self, gate: str, outer: Dict[str, Any]) -> None:
        if "unhealthy_stalls" in outer:
            stalls = outer["unhealthy_stalls"]
            if isinstance(stalls, bool) or not isinstance(stalls, int) or stalls != 0:
                self.fail(gate, "outer:unhealthy_stalls: expected 0")

        for field in ("controller_state", "run_state", "state"):
            if field in outer:
                val = outer[field]
                if not isinstance(val, str) or not val.strip():
                    self.fail(gate, f"outer:{field}: must be a non-empty string")
                else:
                    norm = self._normalize_state(val)
                    if (
                        norm not in HEALTHY_IDLE_STATES
                        and norm not in HEALTHY_ACTIVE_STATES
                    ):
                        self.fail(gate, f"outer:{field}: unhealthy controller state")

        for field in ("idle_healthy", "healthy_idle", "idle_ok", "healthy"):
            if field in outer:
                val = outer[field]
                if not isinstance(val, bool) or val is not True:
                    self.fail(gate, f"outer:{field}: must be true when reported")

        for field in ("idle_allowed", "idle_is_allowed"):
            if field in outer:
                val = outer[field]
                if not isinstance(val, bool) or val is not True:
                    self.fail(gate, f"outer:{field}: must be true when reported")

        # Nested adapter forms beside the wrapped telemetry (issue #498):
        # the outer envelope's own idle view must obey the same contract.
        for field in ("idle", "idle_state"):
            if field in outer:
                self._validate_outer_idle_object(gate, f"outer:{field}", outer[field])

    def validate_stuck_idle(self) -> None:
        gate = "zero_stuck_healthy_idle"
        stuck, _ = self.number(
            gate, ("stuck_false_positives",), integer=True
        )
        stalls, _ = self.number(
            gate, ("unhealthy_stalls",), integer=True
        )
        if stuck is not None and stuck != 0:
            self.fail(gate, "stuck_false_positives: expected 0")
        if stalls is not None and stalls != 0:
            self.fail(gate, "unhealthy_stalls: expected 0")

        state, healthy, allowed, source = self.idle_details()
        if state is MISSING:
            self.fail(gate, "controller_state: missing required field")
        elif not isinstance(state, str) or not state.strip():
            self.fail(gate, "controller_state: must be a non-empty string")
        else:
            normalized = state.strip().lower().replace("-", "_")
            is_idle = normalized in HEALTHY_IDLE_STATES
            if not is_idle and normalized not in HEALTHY_ACTIVE_STATES:
                self.fail(gate, f"{source}: unhealthy controller state")

            if is_idle:
                if healthy is MISSING:
                    self.fail(gate, "idle_healthy: missing required field for idle state")
                elif not isinstance(healthy, bool):
                    self.fail(gate, "idle_healthy: must be a JSON boolean")
                elif not healthy:
                    self.fail(gate, "idle_healthy: idle state must be healthy")

                if allowed is not MISSING:
                    if not isinstance(allowed, bool):
                        self.fail(gate, "idle_allowed: must be a JSON boolean")
                    elif not allowed:
                        self.fail(gate, "idle_allowed: idle state is not allowed")
            else:
                if healthy is not MISSING and not isinstance(healthy, bool):
                    self.fail(gate, "idle_healthy: must be a JSON boolean")
                elif healthy is False:
                    self.fail(gate, "idle_healthy: expected true when reported")
                if allowed is not MISSING and not isinstance(allowed, bool):
                    self.fail(gate, "idle_allowed: must be a JSON boolean")

        if source != "supervisor:supervisor.state.kind":
            self._validate_supervisor_entry(
                gate,
                self.data.get("supervisor", MISSING),
                "supervisor:supervisor",
            )
        if self.outer is not None:
            if source != "outer_supervisor:supervisor.state.kind":
                self._validate_supervisor_entry(
                    gate,
                    self.outer.get("supervisor", MISSING),
                    "outer:supervisor",
                )
            self._validate_outer_idle_fields(gate, self.outer)

    def validate_landings_per_hour(self) -> None:
        landings_names = ("landings", "landing_count", "landings_total")
        hours_names = (
            "elapsed_hours",
            "duration_hours",
            "run_hours",
        )
        seconds_names = ("elapsed_seconds", "duration_seconds", "run_seconds")
        milliseconds_names = ("elapsed_ms", "duration_ms", "run_ms")
        direct_names = ("landings_per_hour",)

        landings_value, _ = self.find(landings_names)
        hours_value, _ = self.find(hours_names)
        seconds_value, _ = self.find(seconds_names)
        ms_value, _ = self.find(milliseconds_names)
        direct_value, _ = self.find(direct_names)

        direct: Optional[float] = None
        if direct_value is not MISSING:
            direct, _ = self.number(
                None, direct_names, minimum=0.0
            )

        has_time = any(
            value is not MISSING
            for value in (hours_value, seconds_value, ms_value)
        )
        if landings_value is MISSING and not has_time:
            if direct_value is MISSING:
                self.fail(
                    None,
                    "landings_per_hour: provide landings plus elapsed_hours "
                    "(or elapsed_seconds), or landings_per_hour",
                )
            elif direct is not None:
                self.metrics["landings_per_hour"] = direct
            return

        if landings_value is MISSING:
            self.fail(None, "landings: missing required field")
            return
        if not has_time:
            self.fail(None, "elapsed_hours: missing required time field")
            return

        landings, _ = self.number(None, landings_names, integer=True)
        hours: Optional[float] = None
        if hours_value is not MISSING:
            hours, _ = self.number(None, hours_names, strict_minimum=True)
        elif seconds_value is not MISSING:
            seconds, _ = self.number(
                None, seconds_names, strict_minimum=True
            )
            if seconds is not None:
                hours = seconds / 3600.0
                if not math.isfinite(hours) or hours <= 0.0:
                    self.fail(None, "elapsed_seconds: duration underflowed")
                    hours = None
        else:
            milliseconds, _ = self.number(
                None, milliseconds_names, strict_minimum=True
            )
            if milliseconds is not None:
                hours = milliseconds / 3_600_000.0
                if not math.isfinite(hours) or hours <= 0.0:
                    self.fail(None, "elapsed_ms: duration underflowed")
                    hours = None

        if landings is not None and hours is not None and hours > 0.0:
            try:
                rate = landings / hours
            except (OverflowError, ZeroDivisionError):
                self.fail(None, "landings_per_hour: computed rate overflowed")
            else:
                if not math.isfinite(rate):
                    self.fail(None, "landings_per_hour: computed rate non-finite")
                else:
                    self.metrics["landings_per_hour"] = rate

    def validate_usd_per_objective(self) -> None:
        cost_names = ("cost_usd", "total_cost_usd", "usd_cost")
        objective_names = (
            "objectives",
            "objective_count",
            "completed_objectives",
            "objectives_completed",
        )
        direct_names = ("usd_per_objective",)

        cost_value, _ = self.find(cost_names)
        objectives_value, _ = self.find(objective_names)
        direct_value, _ = self.find(direct_names)

        direct: Optional[float] = None
        if direct_value is not MISSING:
            direct, _ = self.number(None, direct_names, minimum=0.0)

        if cost_value is MISSING and objectives_value is MISSING:
            if direct_value is MISSING:
                self.fail(
                    None,
                    "usd_per_objective: provide cost_usd plus objectives, "
                    "or usd_per_objective",
                )
            elif direct is not None:
                self.metrics["usd_per_objective"] = direct
            return

        if cost_value is MISSING:
            self.fail(None, "cost_usd: missing required field")
            return
        if objectives_value is MISSING:
            self.fail(None, "objectives: missing required field")
            return

        cost, _ = self.number(None, cost_names, minimum=0.0)
        objectives, _ = self.number(
            None, objective_names, minimum=1, integer=True
        )
        if cost is not None and objectives is not None and objectives > 0:
            try:
                usd_rate = cost / objectives
            except (OverflowError, ZeroDivisionError):
                self.fail(None, "usd_per_objective: computed ratio overflowed")
            else:
                if not math.isfinite(usd_rate):
                    self.fail(None, "usd_per_objective: computed ratio non-finite")
                else:
                    self.metrics["usd_per_objective"] = usd_rate

    def run(self) -> Dict[str, Any]:
        self.validate_human()
        self.validate_residents()
        self.validate_fission()
        self.validate_tick()
        self.validate_stuck_idle()
        self.validate_landings_per_hour()
        self.validate_usd_per_objective()

        gates = {gate: self.gate_ok[gate] for gate in GATE_IDS}
        ok = all(gates.values()) and self.metrics_valid and not self.errors
        return {
            "verdict": "PASS" if ok else "FAIL",
            "status": "pass" if ok else "fail",
            "ok": ok,
            "passed": ok,
            "gates": gates,
            "gate_errors": self.gate_errors,
            "metrics": self.metrics,
            "metrics_valid": self.metrics_valid,
            "errors": self.errors,
            **self.metrics,
        }


def read_input(
    path: Optional[str],
) -> Tuple[Dict[str, Any], Optional[Dict[str, Any]]]:
    if path and path != "-":
        try:
            with Path(path).open("rb") as handle:
                raw = handle.read(MAX_INPUT_BYTES + 1)
        except OSError as exc:
            raise InputError(f"input: cannot read JSON ({type(exc).__name__})") from None
    else:
        try:
            raw = sys.stdin.buffer.read(MAX_INPUT_BYTES + 1)
        except OSError as exc:
            raise InputError(f"input: cannot read stdin ({type(exc).__name__})") from None

    if len(raw) > MAX_INPUT_BYTES:
        raise InputError("input: JSON exceeds 4 MiB limit")
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        raise InputError("input: JSON must be UTF-8") from None

    try:
        data = json.loads(
            text,
            parse_constant=reject_constant,
            object_pairs_hook=reject_duplicate_keys,
        )
    except DuplicateKeyError:
        raise InputError("input: duplicate JSON object keys are not allowed") from None
    except json.JSONDecodeError as exc:
        raise InputError(
            f"input: invalid JSON at line {exc.lineno}, column {exc.colno}"
        ) from None
    except (ValueError, RecursionError):
        raise InputError("input: invalid or unsupported JSON value") from None

    if not isinstance(data, dict):
        raise InputError("input: top-level JSON value must be an object")

    # Status collectors commonly wrap the run record.  Accept a single
    # explicitly named telemetry object, but never search arbitrary arrays.
    telemetry_markers = (
        "human_interventions",
        "resident_missing_count",
        "split_count",
        "tick_p99_ms",
        "stuck_false_positives",
    )
    outer: Optional[Dict[str, Any]] = None
    if not any(name in data for name in telemetry_markers):
        for wrapper in ("telemetry", "run"):
            nested = data.get(wrapper)
            if isinstance(nested, dict):
                outer = data
                data = nested
                break
    return data, outer


class Parser(argparse.ArgumentParser):
    def error(self, message: str) -> None:  # type: ignore[override]
        raise InputError("cli: invalid arguments")


def parse_args(argv: Optional[Sequence[str]]) -> argparse.Namespace:
    parser = Parser(
        description="Validate Layer-2 run telemetry and emit a JSON verdict."
    )
    parser.add_argument("input_positional", nargs="?", help="telemetry JSON file")
    parser.add_argument(
        "-i", "--input", "--telemetry", dest="input_option", help="telemetry JSON file"
    )
    parser.add_argument(
        "-o", "--output", "--verdict-out", help="also write the verdict JSON here"
    )
    parser.add_argument("--pretty", action="store_true", help="indent JSON output")
    args = parser.parse_args(argv)
    if (
        args.input_positional
        and args.input_option
        and args.input_positional != args.input_option
    ):
        raise InputError("cli: conflicting input paths")
    args.input = args.input_option or args.input_positional
    if not args.input and sys.stdin.isatty():
        raise InputError("cli: an input file or piped JSON is required")
    return args


def main(argv: Optional[Sequence[str]] = None) -> int:
    args: Optional[argparse.Namespace] = None
    try:
        args = parse_args(argv)
        data, outer = read_input(args.input)
        verdict = Validator(data, outer=outer).run()
    except InputError as exc:
        verdict = failure_verdict([str(exc)])
    except Exception:
        # Never emit a traceback that could contain input paths or values.
        verdict = failure_verdict(["input: unexpected validation failure"])

    if args is not None and args.output:
        try:
            serialized = json.dumps(verdict, allow_nan=False)
            Path(args.output).write_text(serialized + "\n", encoding="utf-8")
        except (OSError, ValueError):
            verdict["ok"] = False
            verdict["passed"] = False
            verdict["verdict"] = "FAIL"
            verdict["status"] = "fail"
            verdict["errors"].append("output: cannot write verdict JSON")

    try:
        text = json.dumps(
            verdict,
            allow_nan=False,
            indent=2 if args is not None and args.pretty else None,
            sort_keys=True,
        )
        sys.stdout.write(text + "\n")
    except (OSError, ValueError):
        return 1
    return 0 if verdict["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
