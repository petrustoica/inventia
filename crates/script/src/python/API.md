# Writing an Inventia Python script

A script describes solid bodies with the `inventia_py` module. Each body it leaves becomes a part (mode New), or is joined to / cut from the existing parts (mode Add / Remove). Start every script with `import inventia_py as cad`.

- **Units**: lengths in mm, angles in **radians** (`math.radians(30)`). Parameters with the unit `deg` arrive in degrees: convert them.
- **Coordinates**: the script's XY plane is the plane chosen for the feature; +Z points away from it. On a face of a part, +Z points out of the part, so a script used with Remove must build its bodies towards -Z (negative depth).
- **Parameters**: `cad.param("teeth", 20)` reads a value the person can change later. Values are floats: use `int(...)` for counts.
- The script only sees its own bodies, not the parts, faces or variables of the document. Pass sizes in as parameters.
- It must finish within 10 seconds. It needs no files, network or other packages: use only `inventia_py`, `math` and the standard library's pure functions.
- An error stops the feature and names the line. Use `cad.error("text")` for sizes that make no sense.

## Example: plate with a hole pattern

```python
import inventia_py as cad

w = cad.param("width", 80)
d = cad.param("depth", 50)
t = cad.param("thickness", 6)
hole = cad.param("hole_diameter", 5)
edge = cad.param("hole_edge_distance", 8)
if 2 * edge >= min(w, d):
    cad.error("The holes do not fit on the plate")

sk = cad.Sketch().center_rect([0, 0], w, d)
for x in (-1, 1):
    for y in (-1, 1):
        sk.circle([x * (w / 2 - edge), y * (d / 2 - edge)], hole / 2)
plate = cad.extrude(sk, t)                     # inner circles are holes
cad.fillet(plate, 4, cad.edges_and(cad.edges_parallel([0, 0, 1]), cad.edges_straight()))
cad.set_name(plate, "Plate")
```

## Example: spur gear

```python
import math
import inventia_py as cad

m = cad.param("module", 2)
z = int(cad.param("teeth", 20))
width = cad.param("width", 10)
bore = cad.param("bore", 8)
pa = math.radians(cad.param("pressure_angle", 20))

r = m * z / 2                                  # pitch, base, tip and root radius
rb, ra, rf = r * math.cos(pa), r + m, r - 1.25 * m
inv = lambda a: math.tan(a) - a
half = math.pi / (2 * z) + inv(pa)             # half tooth angle at the base circle

def flank(k):
    rad = max(rb, rf) + (ra - max(rb, rf)) * k / 8.0
    return rad, half - inv(math.acos(min(1.0, rb / rad)))

points = []
for i in range(z):
    a = 2 * math.pi * i / z
    side = [flank(k) for k in range(9)]
    if rf < rb:
        side.insert(0, (rf, half))
    points += [[q * math.cos(a - t), q * math.sin(a - t)] for q, t in side]
    points += [[q * math.cos(a + t), q * math.sin(a + t)] for q, t in reversed(side)]
sk = cad.Sketch().polygon(points).circle([0, 0], bore / 2)
cad.set_name(cad.extrude(sk, width), "Gear %d teeth" % z)
```

## Example: turned part and copies around an axis

```python
import math
import inventia_py as cad

# Half section in the XZ plane: x = radius, second coordinate = height.
half = cad.Sketch(cad.PLANE_XZ).polygon([[0, 0], [30, 0], [30, 6], [12, 6], [12, 25], [0, 25]])
hub = cad.revolve(half, [0, 0, 0], [0, 0, 1])
hole = cad.extrude(cad.Sketch(cad.PLANE_XY.offset(-1)).circle([21, 0], 2.5), 8)
holes = [hole] + cad.pattern_circular(hole, [0, 0, 0], [0, 0, 1], 6)
cad.subtract(hub, holes)
```

## Planes

- `cad.Plane(origin, normal, x=None)`: `.offset(distance)`, `.to_world(u, v)`, `.from_world(point)`.
- `cad.PLANE_XY`, `cad.PLANE_XZ` (normal -Y, second coordinate = Z), `cad.PLANE_YZ` (normal +X).

## Sketch

`cad.Sketch(plane=cad.PLANE_XY)`; every call returns the sketch, so calls can be chained. Points are `[u, v]`. Closed loops become the profile; a loop inside another is a hole. Open lines are ignored with a warning.

- `line(a, b)`, `polyline(points, closed=False)`, `polygon(points)`
- `rect(corner1, corner2)`, `center_rect(center, width, height)`, `regular_polygon(center, radius, sides, start_angle=0)`
- `circle(center, radius)`, `arc(center, radius, start_angle, end_angle)` (counter-clockwise), `arc3(start, middle, end)`
- `slot(a, b, width)`, `ellipse(center, rx, ry, rotation=0, segments=64)`
- `spline(points, closed=False, samples=8)`, `bezier(control_points, samples=24)` (many short lines)
- `profile(filter_inner=True)`: the regions as a `Profile`; `False` also gives the shapes inside holes. Profiles on one plane add with `+`.

## Solids (return a `Body`, or the changed bodies)

- `extrude(sketch, depth, mode="new", targets=None, symmetric=False, depth2=0, through_all=False)`: along the plane's normal; negative depth goes the other way; `depth2` goes backwards as well.
- `revolve(sketch, axis_origin, axis_direction, angle=2*pi, mode="new", targets=None, symmetric=False, start_angle=0)`: the sketch must lie on one side of the axis.
- `mode` is `"new"`, `"add"`, `"remove"` or `"intersect"`; all but `"new"` work on `targets` (default: all bodies made so far).
- `union(a, b, ...)`, `subtract(targets, tools, keep_tools=False)`, `intersect(targets, tools, keep_tools=False)`, `boolean(kind, targets, tools)`.
- `bodies()`: all bodies made so far. `delete(bodies)`: remove helper bodies.

## Moving and copying

- `translate(bodies, vector, copy=False)`, `rotate(bodies, axis_origin, axis_direction, angle, copy=False)`, `mirror(bodies, plane, copy=True, merge=False)`
- `pattern_linear(bodies, direction, spacing, count, merge=False)`, `pattern_circular(bodies, axis_origin, axis_direction, count, total_angle=2*pi, merge=False)`: `count` includes the original; they return only the new copies. `merge=True` joins the copies to the original.
- `pattern(bodies, matrices, merge=False)`, `transform(bodies, matrix, copy=False)` with 3x4 matrices from `mat_identity()`, `mat_translate(v)`, `mat_rotate(axis_origin, axis_direction, angle)`, `mat_mirror(plane)`, `mat_mul(a, b)` (first b, then a), `mat_apply(m, point)`. No scaling.

## Edges

- `fillet(bodies, radius, edges=None)`, `chamfer(bodies, distance, edges=None, distance2=None)`; without `edges`, all edges.
- Selectors: `edges_all()`, `edges_parallel(direction)`, `edges_in_plane(plane)`, `edges_near(points, tolerance=0.5)`, `edges_straight()`, `edges_curved()`, `edges_and(a, b)`, `edges_or(a, b)`.
- Do fillets last; a radius larger than the wall next to it fails.

## Parts and messages

- `set_name(bodies, name)`, `set_appearance(bodies, (r, g, b))` with 0 to 1 per colour, `set_material(bodies, name, density, youngs_modulus_mpa, poisson_ratio, yield_strength_mpa)` (g/cm3 and MPa). Only for parts the script creates (mode New).
- `info(text)`, `warn(text)`, `error(text)` (raises `FeatureError` and stops the script). `PARAMS` is a dict with all parameters.
