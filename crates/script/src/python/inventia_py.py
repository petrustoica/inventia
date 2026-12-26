"""inventia_py -- Inventia script runtime v2 ("op-list").

A script builds geometry by calling the functions below. Every call appends an
operation to an operation list which the Inventia kernel evaluates with exact
OpenCASCADE operations after the script exits. Nothing here touches the CAD
kernel directly, so scripts stay fast and deterministic.

Coordinates: millimetres and radians. The script "world" is the feature's own
frame: its XY plane (normal +Z) is the sketch plane chosen for the feature in
Inventia, so a script written for the Top plane works on any plane or face.
"""

import math

__all__ = [
    "PARAMS", "FeatureError", "Plane", "PLANE_XY", "PLANE_XZ", "PLANE_YZ", "Body", "Sketch", "Profile",
    "param", "extrude", "revolve", "boolean", "union", "subtract", "intersect", "transform", "translate",
    "rotate", "mirror", "pattern_linear", "pattern_circular", "pattern", "fillet", "chamfer", "delete",
    "edges_all", "edges_parallel", "edges_in_plane", "edges_near", "edges_straight", "edges_curved",
    "edges_and", "edges_or", "mat_identity", "mat_translate", "mat_rotate", "mat_mirror", "mat_mul",
    "mat_apply", "info", "warn", "error", "bodies", "set_name", "set_appearance", "set_material",
]

PARAMS = {}
_OPS = []
_MESSAGES = []
_LIVE = []          # live body ids, in creation order
_COUNTER = [0]
TOL = 1e-6


class FeatureError(Exception):
    """Raised by scripts to report a regeneration error to the user."""


# ----------------------------------------------------------------------------- small vector helpers
def _v3(p):
    p = list(p)
    if len(p) == 2:
        p.append(0.0)
    if len(p) != 3:
        raise FeatureError("expected a 2D or 3D point, got %r" % (p,))
    return [float(p[0]), float(p[1]), float(p[2])]


def _v2(p):
    p = list(p)
    if len(p) < 2:
        raise FeatureError("expected a 2D point, got %r" % (p,))
    return [float(p[0]), float(p[1])]


def _add(a, b):
    return [a[0] + b[0], a[1] + b[1], a[2] + b[2]]


def _sub(a, b):
    return [a[0] - b[0], a[1] - b[1], a[2] - b[2]]


def _mul(a, s):
    return [a[0] * s, a[1] * s, a[2] * s]


def _dot(a, b):
    return a[0] * b[0] + a[1] * b[1] + a[2] * b[2]


def _cross(a, b):
    return [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]


def _norm(a):
    return math.sqrt(_dot(a, a))


def _unit(a):
    n = _norm(a)
    if n < 1e-12:
        raise FeatureError("zero-length direction vector")
    return [a[0] / n, a[1] / n, a[2] / n]


def _perp(n):
    a = [1.0, 0.0, 0.0] if abs(n[0]) < 0.9 else [0.0, 1.0, 0.0]
    return _unit(_sub(a, _mul(n, _dot(a, n))))


# ----------------------------------------------------------------------------- planes
class Plane(object):
    """A plane in script coordinates: origin, unit normal and unit x direction."""

    def __init__(self, origin=(0.0, 0.0, 0.0), normal=(0.0, 0.0, 1.0), x=None):
        self.origin = _v3(origin)
        self.normal = _unit(_v3(normal))
        if x is None:
            x = _perp(self.normal)
        x = _v3(x)
        x = _sub(x, _mul(self.normal, _dot(x, self.normal)))
        if _norm(x) < 1e-9:
            x = _perp(self.normal)
        self.x = _unit(x)
        self.y = _cross(self.normal, self.x)

    def to_world(self, u, v=None):
        if v is None:
            u, v = u[0], u[1]
        return _add(self.origin, _add(_mul(self.x, u), _mul(self.y, v)))

    def from_world(self, p):
        d = _sub(_v3(p), self.origin)
        return [_dot(d, self.x), _dot(d, self.y)]

    def offset(self, distance):
        return Plane(_add(self.origin, _mul(self.normal, distance)), self.normal, self.x)

    def to_json(self):
        return {"origin": self.origin, "normal": self.normal, "x": self.x}

    def __repr__(self):
        return "Plane(origin=%r, normal=%r, x=%r)" % (self.origin, self.normal, self.x)


PLANE_XY = Plane((0, 0, 0), (0, 0, 1), (1, 0, 0))
PLANE_XZ = Plane((0, 0, 0), (0, -1, 0), (1, 0, 0))
PLANE_YZ = Plane((0, 0, 0), (1, 0, 0), (0, 1, 0))


# ----------------------------------------------------------------------------- bodies
class Body(object):
    """Handle to a body produced by an operation (identified by a string id)."""

    def __init__(self, id):
        self.id = id

    def __repr__(self):
        return "Body(%r)" % self.id

    def __eq__(self, other):
        return isinstance(other, Body) and other.id == self.id

    def __hash__(self):
        return hash(self.id)

    def set_name(self, name):
        set_name(self, name)
        return self

    def set_appearance(self, color, transparent=None):
        set_appearance(self, color, transparent)
        return self

    def set_material(self, *material, **fields):
        set_material(self, *material, **fields)
        return self


def _new_id(prefix):
    _COUNTER[0] += 1
    return "%s%d" % (prefix, _COUNTER[0])


def _ids(bodies, what="bodies"):
    if bodies is None:
        return list(_LIVE)
    if isinstance(bodies, (Body, str)):
        bodies = [bodies]
    out = []
    for b in bodies:
        bid = b.id if isinstance(b, Body) else str(b)
        if bid not in _LIVE:
            raise FeatureError("%s: body %r does not exist (deleted or never created)" % (what, bid))
        if bid not in out:
            out.append(bid)
    return out


def bodies():
    """All live bodies created by this script, in creation order."""
    return [Body(b) for b in _LIVE]


# ----------------------------------------------------------------------------- sketches
def _seg_line(a, b):
    return {"t": "l", "a": _v2(a), "b": _v2(b)}


def _seg_arc(a, m, b):
    return {"t": "a", "a": _v2(a), "m": _v2(m), "b": _v2(b)}


def _seg_circle(c, r):
    return {"t": "c", "c": _v2(c), "r": float(r)}


def _seg_reverse(s):
    if s["t"] == "l":
        return {"t": "l", "a": s["b"], "b": s["a"]}
    if s["t"] == "a":
        return {"t": "a", "a": s["b"], "m": s["m"], "b": s["a"]}
    return s


def _arc_points(a, m, b, n=16):
    # circle through three points
    ax, ay = a
    bx, by = m
    cx, cy = b
    d = 2.0 * (ax * (by - cy) + bx * (cy - ay) + cx * (ay - by))
    if abs(d) < 1e-12:
        return [a, b]
    ux = ((ax * ax + ay * ay) * (by - cy) + (bx * bx + by * by) * (cy - ay) + (cx * cx + cy * cy) * (ay - by)) / d
    uy = ((ax * ax + ay * ay) * (cx - bx) + (bx * bx + by * by) * (ax - cx) + (cx * cx + cy * cy) * (bx - ax)) / d
    r = math.hypot(ax - ux, ay - uy)
    t0 = math.atan2(ay - uy, ax - ux)
    tm = math.atan2(by - uy, bx - ux)
    t1 = math.atan2(cy - uy, cx - ux)

    def ccw_delta(f, t):
        x = (t - f) % (2 * math.pi)
        return x

    if ccw_delta(t0, tm) <= ccw_delta(t0, t1):
        sweep = ccw_delta(t0, t1)
    else:
        sweep = -ccw_delta(t1, t0)
    return [[ux + r * math.cos(t0 + sweep * k / n), uy + r * math.sin(t0 + sweep * k / n)] for k in range(n + 1)]


def _seg_points(s):
    if s["t"] == "l":
        return [s["a"], s["b"]]
    if s["t"] == "a":
        return _arc_points(s["a"], s["m"], s["b"])
    c, r = s["c"], s["r"]
    return [[c[0] + r * math.cos(2 * math.pi * k / 48), c[1] + r * math.sin(2 * math.pi * k / 48)] for k in range(49)]


def _loop_polygon(loop):
    pts = []
    for s in loop:
        sp = _seg_points(s)
        pts.extend(sp[:-1] if len(loop) > 1 or s["t"] != "c" else sp[:-1])
    return pts


def _signed_area(poly):
    a = 0.0
    n = len(poly)
    for i in range(n):
        x0, y0 = poly[i]
        x1, y1 = poly[(i + 1) % n]
        a += x0 * y1 - x1 * y0
    return 0.5 * a


def _point_in_poly(p, poly):
    x, y = p
    inside = False
    n = len(poly)
    j = n - 1
    for i in range(n):
        xi, yi = poly[i]
        xj, yj = poly[j]
        if (yi > y) != (yj > y):
            xc = xi + (y - yi) * (xj - xi) / (yj - yi)
            if x < xc:
                inside = not inside
        j = i
    return inside


def _interior_probe(poly):
    """A point strictly inside a simple polygon (probe near the first edge's midpoint)."""
    area = _signed_area(poly)
    n = len(poly)
    best = None
    for i in range(n):
        a = poly[i]
        b = poly[(i + 1) % n]
        ex, ey = b[0] - a[0], b[1] - a[1]
        el = math.hypot(ex, ey)
        if el < 1e-9:
            continue
        # inward normal
        nx, ny = (-ey / el, ex / el) if area > 0 else (ey / el, -ex / el)
        for eps in (1e-4, 1e-3, 1e-2):
            p = [(a[0] + b[0]) * 0.5 + nx * eps * max(1.0, el), (a[1] + b[1]) * 0.5 + ny * eps * max(1.0, el)]
            if _point_in_poly(p, poly):
                return p
        if best is None:
            best = [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5]
    return best or poly[0]


class Profile(object):
    """Closed regions on a plane: each region is an outer loop plus hole loops."""

    def __init__(self, plane, regions):
        self.plane = plane
        self.regions = regions

    def __add__(self, other):
        if other.plane is not self.plane and other.plane.to_json() != self.plane.to_json():
            raise FeatureError("cannot combine profiles on different planes")
        return Profile(self.plane, self.regions + other.regions)

    def to_json(self):
        return {"plane": self.plane.to_json(), "regions": self.regions}


class Sketch(object):
    """2D geometry on a plane. Closed chains of curves become profile regions."""

    def __init__(self, plane=None, tolerance=1e-5):
        self.plane = plane if plane is not None else PLANE_XY
        self.tol = float(tolerance)
        self.segments = []

    # -- primitives (all coordinates are 2D in the sketch plane)
    def line(self, a, b):
        a, b = _v2(a), _v2(b)
        if math.hypot(b[0] - a[0], b[1] - a[1]) > self.tol:
            self.segments.append(_seg_line(a, b))
        return self

    def arc3(self, start, mid, end):
        self.segments.append(_seg_arc(start, mid, end))
        return self

    def arc(self, center, radius, start_angle, end_angle):
        """Counter-clockwise arc from start_angle to end_angle (radians)."""
        c = _v2(center)
        if end_angle < start_angle:
            end_angle += 2 * math.pi * math.ceil((start_angle - end_angle) / (2 * math.pi))
        if end_angle - start_angle >= 2 * math.pi - 1e-12:
            return self.circle(c, radius)
        mid = 0.5 * (start_angle + end_angle)
        p = lambda t: [c[0] + radius * math.cos(t), c[1] + radius * math.sin(t)]
        self.segments.append(_seg_arc(p(start_angle), p(mid), p(end_angle)))
        return self

    def circle(self, center, radius):
        if radius <= 0:
            raise FeatureError("circle radius must be positive (got %r)" % radius)
        self.segments.append(_seg_circle(center, radius))
        return self

    def polyline(self, points, closed=False):
        pts = [_v2(p) for p in points]
        for i in range(len(pts) - 1):
            self.line(pts[i], pts[i + 1])
        if closed and len(pts) > 2:
            self.line(pts[-1], pts[0])
        return self

    def polygon(self, points):
        return self.polyline(points, closed=True)

    def rect(self, corner1, corner2):
        (x0, y0), (x1, y1) = _v2(corner1), _v2(corner2)
        return self.polygon([[x0, y0], [x1, y0], [x1, y1], [x0, y1]])

    def center_rect(self, center, width, height):
        cx, cy = _v2(center)
        return self.rect([cx - width / 2.0, cy - height / 2.0], [cx + width / 2.0, cy + height / 2.0])

    def regular_polygon(self, center, radius, sides, start_angle=0.0):
        cx, cy = _v2(center)
        n = int(sides)
        if n < 3:
            raise FeatureError("a regular polygon needs at least 3 sides")
        return self.polygon([[cx + radius * math.cos(start_angle + 2 * math.pi * k / n),
                              cy + radius * math.sin(start_angle + 2 * math.pi * k / n)] for k in range(n)])

    def slot(self, a, b, width):
        (ax, ay), (bx, by) = _v2(a), _v2(b)
        r = width / 2.0
        L = math.hypot(bx - ax, by - ay)
        if L < self.tol:
            return self.circle([ax, ay], r)
        ux, uy = (bx - ax) / L, (by - ay) / L
        nx, ny = -uy, ux
        p1 = [ax + nx * r, ay + ny * r]
        p2 = [bx + nx * r, by + ny * r]
        p3 = [bx - nx * r, by - ny * r]
        p4 = [ax - nx * r, ay - ny * r]
        self.line(p4, p3)
        self.arc3(p3, [bx + ux * r, by + uy * r], p2)
        self.line(p2, p1)
        self.arc3(p1, [ax - ux * r, ay - uy * r], p4)
        return self

    def ellipse(self, center, rx, ry, rotation=0.0, segments=64):
        cx, cy = _v2(center)
        c, s = math.cos(rotation), math.sin(rotation)
        pts = []
        for k in range(int(segments)):
            t = 2 * math.pi * k / segments
            x, y = rx * math.cos(t), ry * math.sin(t)
            pts.append([cx + c * x - s * y, cy + s * x + c * y])
        return self.polygon(pts)

    def spline(self, points, closed=False, samples=8):
        """Catmull-Rom spline through the points, approximated by a polyline."""
        pts = [_v2(p) for p in points]
        if len(pts) < 2:
            return self
        if closed:
            ext = [pts[-1]] + pts + [pts[0], pts[1]]
            spans = len(pts)
        else:
            ext = [pts[0]] + pts + [pts[-1]]
            spans = len(pts) - 1
        out = []
        for i in range(spans):
            p0, p1, p2, p3 = ext[i], ext[i + 1], ext[i + 2], ext[i + 3]
            for k in range(int(samples)):
                t = k / float(samples)
                t2, t3 = t * t, t * t * t
                out.append([0.5 * ((2 * p1[j]) + (-p0[j] + p2[j]) * t + (2 * p0[j] - 5 * p1[j] + 4 * p2[j] - p3[j]) * t2
                                   + (-p0[j] + 3 * p1[j] - 3 * p2[j] + p3[j]) * t3) for j in (0, 1)])
        if not closed:
            out.append(pts[-1])
        return self.polyline(out, closed=closed)

    def bezier(self, control_points, samples=24):
        cps = [_v2(p) for p in control_points]
        n = len(cps) - 1
        if n < 1:
            return self
        out = []
        for k in range(int(samples) + 1):
            t = k / float(samples)
            x = y = 0.0
            for i, p in enumerate(cps):
                b = math.comb(n, i) * (t ** i) * ((1 - t) ** (n - i))
                x += b * p[0]
                y += b * p[1]
            out.append([x, y])
        return self.polyline(out)

    # -- topology
    def loops(self):
        """Chain segments into closed loops. Open chains are ignored (reported as a warning)."""
        loops = []
        pending = []
        for s in self.segments:
            if s["t"] == "c":
                loops.append([s])
            else:
                pending.append(s)
        tol = max(self.tol, 1e-9)

        def close(p, q):
            return abs(p[0] - q[0]) <= tol and abs(p[1] - q[1]) <= tol

        used = [False] * len(pending)
        open_chains = 0
        for i in range(len(pending)):
            if used[i]:
                continue
            used[i] = True
            chain = [pending[i]]
            start = pending[i]["a"]
            end = pending[i]["b"]
            progress = True
            while not close(start, end) and progress:
                progress = False
                for j in range(len(pending)):
                    if used[j]:
                        continue
                    s = pending[j]
                    if close(s["a"], end):
                        chain.append(s)
                    elif close(s["b"], end):
                        s = _seg_reverse(s)
                        chain.append(s)
                    else:
                        continue
                    used[j] = True
                    end = s["b"]
                    progress = True
                    break
            if close(start, end) and len(chain) >= 1:
                # snap the closing point exactly
                chain[-1] = dict(chain[-1], b=list(start))
                for k in range(1, len(chain)):
                    chain[k] = dict(chain[k], a=list(chain[k - 1]["b"]))
                loops.append(chain)
            else:
                open_chains += 1
        if open_chains:
            warn("sketch: %d open curve chain(s) ignored (only closed loops form regions)" % open_chains)
        return loops

    def regions(self, filter_inner=False):
        """Regions as {"outer": loop, "holes": [loops]}. Nesting is computed from containment.

        filter_inner=True keeps only regions whose outer loop is not inside any other loop
        (e.g. a gear outline with its bore, without the bore disk itself)."""
        loops = self.loops()
        polys = [_loop_polygon(l) for l in loops]
        n = len(loops)
        probes = [_interior_probe(p) if len(p) >= 3 else None for p in polys]
        areas = [abs(_signed_area(p)) if len(p) >= 3 else 0.0 for p in polys]
        parent = [-1] * n
        depth = [0] * n
        for i in range(n):
            if probes[i] is None:
                continue
            containers = [j for j in range(n) if j != i and len(polys[j]) >= 3 and areas[j] > areas[i]
                          and _point_in_poly(probes[i], polys[j])]
            depth[i] = len(containers)
            if containers:
                parent[i] = min(containers, key=lambda j: areas[j])
        out = []
        for i in range(n):
            if len(polys[i]) < 3 or areas[i] < 1e-12:
                continue
            if filter_inner and depth[i] % 2 == 1:
                continue
            holes = [loops[j] for j in range(n) if parent[j] == i and areas[j] > 1e-12]
            out.append({"outer": loops[i], "holes": holes})
        return out

    def profile(self, filter_inner=True):
        regs = self.regions(filter_inner=filter_inner)
        if not regs:
            raise FeatureError("sketch has no closed regions")
        return Profile(self.plane, regs)


def _as_profile(p):
    if isinstance(p, Sketch):
        return p.profile()
    if isinstance(p, Profile):
        return p
    if isinstance(p, (list, tuple)) and p and all(isinstance(x, Profile) for x in p):
        out = p[0]
        for x in p[1:]:
            out = out + x
        return out
    raise FeatureError("expected a Sketch or Profile, got %r" % (p,))


# ----------------------------------------------------------------------------- operations
_MODES = ("new", "add", "remove", "intersect")


def _record(op):
    _OPS.append(op)
    return op


def _mode_targets(mode, targets, what):
    if mode not in _MODES:
        raise FeatureError("%s: mode must be one of %s" % (what, ", ".join(_MODES)))
    if mode == "new":
        return []
    t = _ids(targets, what)
    if not t:
        raise FeatureError("%s: mode %r needs at least one existing script body" % (what, mode))
    return t


def _finish_solid_op(op, mode, id):
    if mode == "new":
        _LIVE.append(id)
        return Body(id)
    return [Body(t) for t in op["targets"]]


def extrude(profile, depth, mode="new", targets=None, symmetric=False, depth2=0.0, through_all=False,
            direction=None, id=None):
    """Extrude a profile along its plane normal.

    depth: distance along the normal (negative extrudes backwards); depth2: extra distance
    in the opposite direction; symmetric: centre the extrusion on the plane;
    through_all: use a very large depth (cuts through everything in that direction);
    direction: optional vector that must be parallel to the plane normal (its sign flips depth)."""
    prof = _as_profile(profile)
    depth = float(depth)
    if direction is not None:
        d = _unit(_v3(direction))
        c = _dot(d, prof.plane.normal)
        if abs(abs(c) - 1.0) > 1e-6:
            raise FeatureError("extrude: only extrusion along the sketch normal is supported")
        if c < 0:
            depth, depth2 = float(depth2), depth
    id = id or _new_id("extrude")
    op = _record({"op": "extrude", "id": id, "profile": prof.to_json(), "depth": depth, "depth2": float(depth2),
                  "symmetric": bool(symmetric), "through_all": bool(through_all), "mode": mode,
                  "targets": _mode_targets(mode, targets, "extrude")})
    return _finish_solid_op(op, mode, id)


def revolve(profile, axis_origin, axis_direction, angle=2 * math.pi, mode="new", targets=None, symmetric=False,
            start_angle=0.0, id=None):
    """Revolve a profile about an axis (script coordinates). Angles in radians."""
    prof = _as_profile(profile)
    id = id or _new_id("revolve")
    op = _record({"op": "revolve", "id": id, "profile": prof.to_json(), "axis_origin": _v3(axis_origin),
                  "axis_dir": _unit(_v3(axis_direction)), "angle": float(angle), "start_angle": float(start_angle),
                  "symmetric": bool(symmetric), "mode": mode, "targets": _mode_targets(mode, targets, "revolve")})
    return _finish_solid_op(op, mode, id)


def boolean(kind, targets, tools=None, keep_tools=False):
    """kind: 'union' | 'subtract' | 'intersect'. Union fuses targets+tools into the first target."""
    if kind not in ("union", "subtract", "intersect"):
        raise FeatureError("boolean: kind must be union, subtract or intersect")
    t = _ids(targets, "boolean targets")
    tl = _ids(tools, "boolean tools") if tools is not None else []
    if kind == "union":
        allb = t + [x for x in tl if x not in t]
        if len(allb) < 2:
            return Body(allb[0]) if allb else None
        t, tl = allb[:1], allb[1:]
    if not t:
        raise FeatureError("boolean: no target bodies")
    _record({"op": "boolean", "kind": kind, "targets": t, "tools": tl, "keep_tools": bool(keep_tools) and kind != "union"})
    if kind == "union" or not keep_tools:
        for x in tl:
            if x in _LIVE and x not in t:
                _LIVE.remove(x)
    return Body(t[0]) if len(t) == 1 else [Body(x) for x in t]


def union(*bodies_):
    flat = []
    for b in bodies_:
        flat.extend(b if isinstance(b, (list, tuple)) else [b])
    return boolean("union", flat)


def subtract(targets, tools, keep_tools=False):
    return boolean("subtract", targets, tools, keep_tools)


def intersect(targets, tools, keep_tools=False):
    return boolean("intersect", targets, tools, keep_tools)


# -- affine matrices are 3x4 row-major lists [[r00, r01, r02, tx], ...]
def mat_identity():
    return [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]]


def mat_translate(v):
    v = _v3(v)
    m = mat_identity()
    for i in range(3):
        m[i][3] = v[i]
    return m


def mat_rotate(axis_origin, axis_direction, angle):
    o = _v3(axis_origin)
    k = _unit(_v3(axis_direction))
    c, s = math.cos(angle), math.sin(angle)
    C = 1 - c
    x, y, z = k
    r = [[c + x * x * C, x * y * C - z * s, x * z * C + y * s],
         [y * x * C + z * s, c + y * y * C, y * z * C - x * s],
         [z * x * C - y * s, z * y * C + x * s, c + z * z * C]]
    t = [o[i] - sum(r[i][j] * o[j] for j in range(3)) for i in range(3)]
    return [r[i] + [t[i]] for i in range(3)]


def mat_mirror(plane):
    n = plane.normal
    o = plane.origin
    r = [[(1.0 if i == j else 0.0) - 2 * n[i] * n[j] for j in range(3)] for i in range(3)]
    t = [o[i] - sum(r[i][j] * o[j] for j in range(3)) for i in range(3)]
    return [r[i] + [t[i]] for i in range(3)]


def mat_mul(a, b):
    """a after b."""
    out = []
    for i in range(3):
        row = [sum(a[i][k] * b[k][j] for k in range(3)) for j in range(3)]
        row.append(sum(a[i][k] * b[k][3] for k in range(3)) + a[i][3])
        out.append(row)
    return out


def mat_apply(m, p):
    p = _v3(p)
    return [sum(m[i][j] * p[j] for j in range(3)) + m[i][3] for i in range(3)]


def _check_rigid(m):
    r = [row[:3] for row in m]
    for i in range(3):
        for j in range(3):
            d = sum(r[k][i] * r[k][j] for k in range(3))
            if abs(d - (1.0 if i == j else 0.0)) > 1e-6:
                raise FeatureError("only rigid transforms (rotation/translation/mirror) are supported; no scaling")
    return [[float(x) for x in row] for row in m]


def transform(bodies_, matrix, copy=False, id=None):
    ids = _ids(bodies_, "transform")
    m = _check_rigid(matrix)
    if not copy:
        _record({"op": "transform", "bodies": ids, "matrix": m})
        return [Body(b) for b in ids]
    id = id or _new_id("copy")
    new_ids = ["%s.%s" % (id, b) for b in ids]
    _record({"op": "pattern", "bodies": ids, "transforms": [m], "ids": [new_ids], "merge": False})
    _LIVE.extend(new_ids)
    return [Body(b) for b in new_ids]


def translate(bodies_, vector, copy=False):
    return transform(bodies_, mat_translate(vector), copy)


def rotate(bodies_, axis_origin, axis_direction, angle, copy=False):
    return transform(bodies_, mat_rotate(axis_origin, axis_direction, angle), copy)


def mirror(bodies_, plane, copy=True, merge=False):
    ids = _ids(bodies_, "mirror")
    if merge:
        _record({"op": "mirror", "bodies": ids, "plane": plane.to_json(), "merge": True})
        return [Body(b) for b in ids]
    return transform(ids, mat_mirror(plane), copy=copy)


def pattern(bodies_, matrices, merge=False, id=None, instance_prefixes=None):
    """Copies of bodies under each matrix. merge=True fuses each copy into its source body."""
    ids = _ids(bodies_, "pattern")
    ms = [_check_rigid(m) for m in matrices]
    id = id or _new_id("pattern")
    if instance_prefixes is None:
        instance_prefixes = ["%s.%d" % (id, k) for k in range(len(ms))]
    new_ids = [["%s.%s" % (instance_prefixes[k], b) for b in ids] for k in range(len(ms))]
    _record({"op": "pattern", "bodies": ids, "transforms": ms, "ids": new_ids, "merge": bool(merge)})
    if merge:
        return [Body(b) for b in ids]
    flat = [b for row in new_ids for b in row]
    _LIVE.extend(flat)
    return [Body(b) for b in flat]


def pattern_linear(bodies_, direction, spacing, count, merge=False):
    d = _unit(_v3(direction))
    return pattern(bodies_, [mat_translate(_mul(d, spacing * k)) for k in range(1, int(count))], merge)


def pattern_circular(bodies_, axis_origin, axis_direction, count, total_angle=2 * math.pi, merge=False):
    n = int(count)
    if n < 2:
        return []
    full = abs(abs(total_angle) - 2 * math.pi) < 1e-9
    step = total_angle / (n if full else (n - 1))
    return pattern(bodies_, [mat_rotate(axis_origin, axis_direction, step * k) for k in range(1, n)], merge)


# -- edge selectors for fillet/chamfer, evaluated by the kernel on the actual B-rep
def edges_all():
    return {"kind": "all"}


def edges_parallel(direction):
    return {"kind": "parallel", "dir": _unit(_v3(direction))}


def edges_in_plane(plane_or_origin, normal=None):
    if isinstance(plane_or_origin, Plane):
        return {"kind": "in_plane", "origin": plane_or_origin.origin, "normal": plane_or_origin.normal}
    return {"kind": "in_plane", "origin": _v3(plane_or_origin), "normal": _unit(_v3(normal))}


def edges_near(points, tolerance=0.5):
    return {"kind": "near", "points": [_v3(p) for p in points], "tol": float(tolerance)}


def edges_straight():
    return {"kind": "straight"}


def edges_curved():
    return {"kind": "curved"}


def edges_and(*sel):
    return {"kind": "and", "items": list(sel)}


def edges_or(*sel):
    return {"kind": "or", "items": list(sel)}


def fillet(bodies_, radius, edges=None):
    if radius <= 0:
        raise FeatureError("fillet radius must be positive")
    ids = _ids(bodies_, "fillet")
    _record({"op": "fillet", "bodies": ids, "radius": float(radius), "edges": edges or edges_all()})
    return [Body(b) for b in ids]


def chamfer(bodies_, distance, edges=None, distance2=None):
    if distance <= 0:
        raise FeatureError("chamfer distance must be positive")
    ids = _ids(bodies_, "chamfer")
    _record({"op": "chamfer", "bodies": ids, "distance": float(distance),
             "distance2": float(distance2 if distance2 is not None else distance), "edges": edges or edges_all()})
    return [Body(b) for b in ids]


def delete(bodies_):
    ids = _ids(bodies_, "delete")
    _record({"op": "delete", "bodies": ids})
    for b in ids:
        _LIVE.remove(b)


# ----------------------------------------------------------------------------- part metadata
# Name, appearance and material of the parts a script creates. Each call is recorded as a
# "meta" op, so it applies to the body as it exists at that point; copies made afterwards by
# pattern/transform(copy=True)/mirror(copy=True) inherit it. The kernel applies metadata to the
# parts the feature creates (mode "New"); user edits in Inventia override script values.
def _meta(bodies_, what, **fields):
    ids = _ids(bodies_, what)
    for b in ids:
        op = {"op": "meta", "body": b}
        op.update(fields)
        _record(op)
    return [Body(b) for b in ids]


def set_name(bodies_, name):
    """Part name shown in Inventia's parts list."""
    name = str(name).strip()
    if not name:
        raise FeatureError("set_name: name must not be empty")
    return _meta(bodies_, "set_name", name=name)


def set_appearance(bodies_, color, transparent=None):
    """color: (r, g, b) or (r, g, b, a), each in 0..1. transparent defaults to a < 1."""
    c = [float(x) for x in color]
    if len(c) == 3:
        c.append(1.0)
    if len(c) != 4:
        raise FeatureError("set_appearance: color needs 3 (RGB) or 4 (RGBA) components, got %d" % len(c))
    for x in c:
        if not (0.0 <= x <= 1.0):
            raise FeatureError("set_appearance: color components must be in 0..1, got %r" % (color,))
    if transparent is None:
        transparent = c[3] < 1.0
    return _meta(bodies_, "set_appearance", color=c, transparent=bool(transparent))


def set_material(bodies_, name, density, youngs_modulus_mpa, poisson_ratio, yield_strength_mpa, ultimate_strength_mpa=None):
    """Full part material: name, density (g/cm3), Young's modulus (MPa), Poisson's ratio (0 <= nu < 0.5),
    yield strength (MPa) and ultimate strength (MPa, defaults to the yield strength)."""
    name = str(name).strip()
    if not name:
        raise FeatureError("set_material: name must not be empty")
    if ultimate_strength_mpa is None:
        ultimate_strength_mpa = yield_strength_mpa
    vals = [float(x) for x in (density, youngs_modulus_mpa, poisson_ratio, yield_strength_mpa, ultimate_strength_mpa)]
    d, e, nu, sy, su = vals
    for label, x in (("density", d), ("Young's modulus", e), ("yield strength", sy)):
        if not (x > 0.0) or math.isinf(x):
            raise FeatureError("set_material: %s must be a positive number, got %r" % (label, x))
    if not (0.0 <= nu < 0.5):
        raise FeatureError("set_material: Poisson's ratio must be in [0, 0.5), got %r" % (nu,))
    if not (su >= sy) or math.isinf(su):
        raise FeatureError("set_material: ultimate strength must be finite and not below the yield strength")
    return _meta(bodies_, "set_material", material={
        "name": name, "density_g_cm3": d, "youngs_modulus_mpa": e, "poisson_ratio": nu,
        "yield_strength_mpa": sy, "ultimate_strength_mpa": su})


# ----------------------------------------------------------------------------- params & messages
def param(name, default=0.0):
    return PARAMS.get(name, default)


def info(msg):
    _MESSAGES.append({"level": "info", "text": str(msg)})


def warn(msg):
    _MESSAGES.append({"level": "warning", "text": str(msg)})


def error(msg):
    raise FeatureError(str(msg))


def _begin(params):
    PARAMS.clear()
    PARAMS.update(params)
    del _OPS[:]
    del _MESSAGES[:]
    del _LIVE[:]
    _COUNTER[0] = 0


def _result():
    return {"version": 2, "ops": list(_OPS), "messages": list(_MESSAGES), "bodies": list(_LIVE)}
