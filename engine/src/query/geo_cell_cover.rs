//! Conservative cover using only the immutable v1.0.36 cell levels.
use super::coordinate;
use crate::query::geo::{AroundRadius, GeoParams};
use std::collections::BTreeSet;

type Bounds = (f64, f64, f64, f64); // min/max latitude, min/max longitude
const TERMS: usize = 256;

fn bounds(params: &GeoParams) -> Option<Vec<Bounds>> {
    if !params.bounding_boxes.is_empty() {
        if params.bounding_boxes.len() > 64 {
            return None;
        }
        return Some(
            params
                .bounding_boxes
                .iter()
                .map(|b| {
                    (
                        b.p1_lat.min(b.p2_lat),
                        b.p1_lat.max(b.p2_lat),
                        b.p1_lng.min(b.p2_lng),
                        b.p1_lng.max(b.p2_lng),
                    )
                })
                .collect(),
        );
    }
    if !params.polygons.is_empty() {
        if params.polygons.len() > 64 || params.polygons.iter().map(Vec::len).sum::<usize>() > 4096
        {
            return None;
        }
        let mut boxes = Vec::new();
        for polygon in &params.polygons {
            let &(lat, lng) = polygon.first()?;
            let mut b = (lat, lat, lng, lng);
            for &(lat, lng) in polygon {
                if !crate::query::geo::coordinates_in_range(lat, lng) {
                    return None;
                }
                b = (b.0.min(lat), b.1.max(lat), b.2.min(lng), b.3.max(lng));
            }
            boxes.push(b);
        }
        return Some(boxes);
    }
    let center = params.around.as_ref()?;
    if !crate::query::geo::coordinates_in_range(center.lat, center.lng) {
        return None;
    }
    let AroundRadius::Meters(radius) = params.around_radius.as_ref()? else {
        return None;
    };
    // Pad the cover by one metre; the final geometry is never widened.
    let angular = (*radius as f64 + 1.0) / crate::query::geo::EARTH_RADIUS_M;
    if angular >= std::f64::consts::PI {
        return None;
    }
    // Expand the spherical bounding rectangle to cover floating-point edges.
    let delta = angular.to_degrees() + 1e-9;
    let lo = (center.lat - delta).max(-90.0);
    let hi = (center.lat + delta).min(90.0);
    if lo <= -90.0 || hi >= 90.0 {
        return Some(vec![(lo, hi, -180.0, 180.0)]);
    }
    let longitude = (angular.sin() / center.lat.to_radians().cos())
        .clamp(-1.0, 1.0)
        .asin()
        .abs()
        .to_degrees()
        + 1e-9;
    let west = center.lng - longitude;
    let east = center.lng + longitude;
    Some(if west < -180.0 {
        vec![(lo, hi, west + 360.0, 180.0), (lo, hi, -180.0, east)]
    } else if east > 180.0 {
        vec![(lo, hi, west, 180.0), (lo, hi, -180.0, east - 360.0)]
    } else {
        vec![(lo, hi, west, east)]
    })
}

pub(crate) fn cell_cover(params: &GeoParams) -> Vec<u64> {
    let Some(boxes) = bounds(params) else {
        return vec![1];
    };
    if boxes.iter().any(|&(a, b, c, d)| {
        !a.is_finite()
            || !b.is_finite()
            || !c.is_finite()
            || !d.is_finite()
            || a < -90.0
            || b > 90.0
            || c < -180.0
            || d > 180.0
            || (a == -90.0 && b == 90.0 && c == -180.0 && d == 180.0)
    }) {
        return vec![1];
    }
    for level in (1_u32..9).rev().map(|half| half * 2) {
        let mut cells = BTreeSet::new();
        let mut complete = true;
        'boxes: for &(a, b, c, d) in &boxes {
            let (a, b, c, d) = (
                coordinate(a, 180.0) >> (32 - level),
                coordinate(b, 180.0) >> (32 - level),
                coordinate(c, 360.0) >> (32 - level),
                coordinate(d, 360.0) >> (32 - level),
            );
            if u64::from(b - a + 1) * u64::from(d - c + 1) > TERMS as u64 {
                complete = false;
                break;
            }
            for lat in a..=b {
                for lng in c..=d {
                    let mut cell = 1;
                    for bit in (0..level).rev() {
                        cell = (cell << 2)
                            | ((((lat >> bit) & 1) as u64) << 1)
                            | ((lng >> bit) & 1) as u64;
                    }
                    cells.insert(cell);
                    if cells.len() > TERMS {
                        complete = false;
                        break 'boxes;
                    }
                }
            }
        }
        if complete {
            return cells.into_iter().collect();
        }
    }
    vec![1]
}
