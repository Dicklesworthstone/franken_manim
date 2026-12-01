"""Map the portal's authored vertex triples to the retained topology's face ordinals."""
import numpy as np


def _face_order(surface, table, resolution, records):
    triangles = np.asarray(table)
    if triangles.dtype.kind not in "iu" or triangles.size % 3:
        return None
    triangles = triangles.reshape(-1, 3)
    if triangles.size and (triangles.min() < -records or triangles.max() >= records):
        return None
    triangles = triangles.astype(np.int64, copy=False)
    if np.any(triangles < 0):
        triangles = np.where(triangles < 0, triangles + records, triangles)
    a, b, c = triangles.T
    if resolution is None:  # OBJ and textured triangle soups have independent vertices.
        count = records // 3
        if not (np.all(a % 3 == 0) and np.array_equal(b, a+1) and np.array_equal(c, a+2)):
            return None
        order = a // 3
    else:
        nu, nv = resolution
        count = 2 * max(0, nu-1) * max(0, nv-1)
        if not count:
            return np.empty(0, dtype="<u4") if not len(a) else None
        # Each UV cell emits [tl, bl, tr], [tr, bl, br].
        second = (c != a+1).astype(np.int64)
        corner = a - second
        if (np.any(corner < 0) or np.any(corner % nv >= nv-1)
                or np.any(corner // nv >= nu-1)
                or not np.array_equal(b, corner+nv)
                or not np.array_equal(c, corner+1+second*nv)):
            return None
        order = 2 * ((corner // nv)*(nv-1) + corner % nv) + second
    if len(order) > count:
        return None
    seen = np.zeros(count, dtype=bool)
    seen[order] = True
    if np.count_nonzero(seen) != len(order):
        return None
    if len(order) < count:
        if resolution is None or "surface_validity" not in surface.data.dtype.names:
            return None
        missing = np.flatnonzero(~seen)
        cell = missing // 2
        corner = (cell // (nv-1)) * nv + cell % (nv-1)
        present = surface.get_sample_validity()
        visible = (present[corner + missing % 2] & present[corner + nv]
                   & present[corner + 1 + (missing % 2) * nv])
        if np.any(visible):
            return None
        # Stage takes full ordinals, then culls hole-touching triangles.
        order = np.concatenate((order, missing))
    return order.astype("<u4", copy=False)


def publish_face_order(surface, indices, topology, publish):
    layout = topology(surface)
    if layout is not None:
        order = _face_order(surface, indices, *layout)
        publish(surface, None if order is None else order.tobytes())
