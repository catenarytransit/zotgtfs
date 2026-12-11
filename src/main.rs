use axum::{Router, extract::State, routing::get};
mod timezone;
use gtfs_realtime::vehicle_position::*;
use gtfs_realtime::*;
use gtfs_structures::{Gtfs, StopTime, Trip};
use jiff::Timestamp;
use prost::Message;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;
use zotgtfs::redo_anteater_express_gtfs;

mod global_assignment;
mod loop_assignment;
mod stop_path;
use loop_assignment::{
    LoopTracker, prepare_loop_assignment, terminal_trip_matches, trip_runs_today,
};

const HISTORY_PATH_ENV: &str = "VEHICLE_HISTORY_PATH";
const DEFAULT_HISTORY_PATH: &str = "vehicle_history.json";
const HISTORY_SAVE_INTERVAL_SECS: u64 = 5;
const HISTORY_MAX_AGE_SECS: u64 = 2 * 60 * 60;
const HISTORY_MAX_SAMPLES: usize = 480;
const HISTORY_MIN_SAMPLE_INTERVAL_SECS: u64 = 10;
const HISTORY_MIN_SAMPLE_DISTANCE_M: f64 = 25.0;
const MATCH_SAMPLE_MAX_AGE_SECS: u64 = 60 * 60;
const TRIP_MATCH_WINDOW_BEFORE_SECS: i32 = 20 * 60;
const TRIP_MATCH_WINDOW_AFTER_SECS: i32 = 30 * 60;
const MAX_REASONABLE_DELAY_SECS: i32 = 30 * 60;
const STOP_OBSERVATION_RADIUS_M: f64 = 85.0;
const STOP_OBSERVATION_FALLBACK_RADIUS_M: f64 = 150.0;
const STOP_VISIT_SAMPLE_GAP_SECS: u64 = 2 * 60;
const STOP_OBSERVATION_TIME_WINDOW_SECS: i32 = 45 * 60;
const STOP_OBSERVATION_MIN_RUNTIME_RATIO: f64 = 0.25;
const CURRENT_DELAY_OBSERVATION_MAX_AGE_SECS: u64 = 15 * 60;
const PREDICTION_MIN_DWELL_SECS: i32 = 20;
const PREDICTION_TREND_DECAY_SECS: f64 = 15.0 * 60.0;
const PREDICTION_RUNTIME_RATIO_MIN: f64 = 0.70;
const PREDICTION_RUNTIME_RATIO_MAX: f64 = 1.50;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PositionSample {
    timestamp: u64,
    latitude: f32,
    longitude: f32,
    speed_mps: Option<f32>,
    heading: Option<f32>,
    transloc_route_id: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StopObservation {
    stop_sequence: u32,
    stop_id: String,
    arrival_epoch_secs: u64,
    departure_epoch_secs: u64,
    closest_distance_m: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct VehicleHistory {
    positions: Vec<PositionSample>,
    #[serde(default)]
    stop_observations: Vec<StopObservation>,
    current_delay_secs: i32,
    assigned_trip_id: Option<String>,
    assigned_route_id: Option<String>,
    assigned_start_time: Option<u32>,
    matched_stop_sequence: Option<u32>,
    matched_stop_id: Option<String>,
    last_transloc_route_id: Option<i32>,
    last_seen: u64,
    #[serde(default)]
    loop_tracker: LoopTracker,
}

impl Default for VehicleHistory {
    fn default() -> Self {
        Self {
            positions: vec![],
            stop_observations: vec![],
            current_delay_secs: 0,
            assigned_trip_id: None,
            assigned_route_id: None,
            assigned_start_time: None,
            matched_stop_sequence: None,
            matched_stop_id: None,
            last_transloc_route_id: None,
            last_seen: 0,
            loop_tracker: LoopTracker::default(),
        }
    }
}

// State shared across axum workers and background updater.
struct AppState {
    gtfs: Gtfs,
    positions_feed: RwLock<Vec<u8>>,
    trip_updates_feed: RwLock<Vec<u8>>,
    history: RwLock<HashMap<i16, VehicleHistory>>,
}

#[derive(Deserialize, Debug)]
#[allow(non_snake_case)]
struct AnteaterExpressData {
    GroundSpeed: f32,
    Heading: f32,
    Latitude: f32,
    Longitude: f32,
    Name: String,
    RouteID: i32,
    VehicleID: i16,
}

#[derive(Clone, Debug)]
struct CandidateTrip {
    trip_id: String,
    route_id: String,
    start_time: u32,
    schedule_start_time: u32,
}

#[derive(Clone, Debug)]
struct TripMatch {
    trip_id: String,
    route_id: String,
    start_time: u32,
    schedule_start_time: u32,
    score: f64,
    delay_secs: i32,
    current_stop_sequence: Option<u32>,
    stop_id: Option<String>,
}

impl TripMatch {
    fn instance_key(&self) -> String {
        format!("{}|{}|{}", self.route_id, self.trip_id, self.start_time)
    }
}

#[derive(Clone, Debug)]
struct StopMatch {
    stop_sequence: u32,
    stop_id: String,
    distance_m: f64,
    scheduled_secs: i32,
    observed_secs: i32,
}

fn format_gtfs_time(seconds: u32) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60
    )
}

fn history_path() -> String {
    std::env::var(HISTORY_PATH_ENV).unwrap_or_else(|_| DEFAULT_HISTORY_PATH.to_string())
}

async fn load_history_from_disk() -> HashMap<i16, VehicleHistory> {
    let path = history_path();
    match tokio::fs::read_to_string(&path).await {
        Ok(contents) => match serde_json::from_str::<HashMap<i16, VehicleHistory>>(&contents) {
            Ok(history) => history,
            Err(err) => {
                eprintln!("Ignoring invalid vehicle history file {}: {}", path, err);
                HashMap::new()
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => HashMap::new(),
        Err(err) => {
            eprintln!("Could not read vehicle history file {}: {}", path, err);
            HashMap::new()
        }
    }
}

async fn save_history_to_disk(history: &HashMap<i16, VehicleHistory>) {
    let path = history_path();
    let path_obj = Path::new(&path);

    if let Some(parent) = path_obj.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(err) = tokio::fs::create_dir_all(parent).await {
                eprintln!(
                    "Could not create vehicle history directory {:?}: {}",
                    parent, err
                );
                return;
            }
        }
    }

    let tmp_path = format!("{}.tmp", path);
    let serialized = match serde_json::to_vec(history) {
        Ok(serialized) => serialized,
        Err(err) => {
            eprintln!("Could not serialize vehicle history: {}", err);
            return;
        }
    };

    if let Err(err) = tokio::fs::write(&tmp_path, serialized).await {
        eprintln!("Could not write vehicle history file {}: {}", tmp_path, err);
        return;
    }

    if let Err(err) = tokio::fs::rename(&tmp_path, &path).await {
        eprintln!("Could not replace vehicle history file {}: {}", path, err);
    }
}

fn la_time(epoch_secs: u64) -> jiff::Zoned {
    Timestamp::from_second(i64::try_from(epoch_secs).expect("timestamp fits i64"))
        .expect("valid timestamp")
        .to_zoned(timezone::get("America/Los_Angeles"))
}

fn la_seconds_past_midnight_from_epoch(epoch_secs: u64) -> u32 {
    let local = la_time(epoch_secs);
    local.hour() as u32 * 3600 + local.minute() as u32 * 60 + local.second() as u32
}

fn la_start_date_string_from_epoch(epoch_secs: u64) -> String {
    la_time(epoch_secs).strftime("%Y%m%d").to_string()
}

fn la_midnight_epoch_secs(epoch_secs: u64) -> i64 {
    // GTFS service-day anchor: local noon minus twelve elapsed hours.
    la_time(epoch_secs)
        .date()
        .at(12, 0, 0, 0)
        .to_zoned(timezone::get("America/Los_Angeles"))
        .unwrap()
        .timestamp()
        .as_second()
        - 43200
}

fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let r = 6_371_000.0_f64;
    let d_lat = (lat2 - lat1).to_radians();
    let d_lon = (lon2 - lon1).to_radians();
    let lat1 = lat1.to_radians();
    let lat2 = lat2.to_radians();

    let a = (d_lat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (d_lon / 2.0).sin().powi(2);
    let c = 2.0 * a.sqrt().atan2((1.0 - a).sqrt());
    r * c
}

fn route_id_matches(transloc_route_id: i32, gtfs_route_id: &str) -> bool {
    let raw_route_id = transloc_route_id.to_string();
    let prefixed_route_id = format!("TL-{}", raw_route_id);
    gtfs_route_id == raw_route_id || gtfs_route_id == prefixed_route_id
}

fn stop_time_secs(stop_time: &StopTime) -> Option<u32> {
    stop_time.departure_time.or(stop_time.arrival_time)
}

fn trip_start_secs(trip: &Trip) -> Option<u32> {
    trip.stop_times.first().and_then(stop_time_secs)
}

fn trip_end_secs(trip: &Trip) -> Option<u32> {
    trip.stop_times.iter().rev().find_map(stop_time_secs)
}

fn candidate_in_current_window(start_time: i32, trip_duration: i32, service_seconds: i32) -> bool {
    service_seconds >= start_time - TRIP_MATCH_WINDOW_BEFORE_SECS
        && service_seconds <= start_time + trip_duration + TRIP_MATCH_WINDOW_AFTER_SECS
}

fn candidate_trip_instances(
    transloc_route_id: i32,
    gtfs: &Gtfs,
    service_seconds: u32,
    now: u64,
) -> Vec<CandidateTrip> {
    let mut candidates = vec![];
    let mut seen = HashSet::new();
    let service_seconds = service_seconds as i32;

    for trip in gtfs.trips.values().filter(|trip| {
        route_id_matches(transloc_route_id, &trip.route_id) && trip_runs_today(gtfs, trip, now)
    }) {
        let Some(base_start) = trip_start_secs(trip) else {
            continue;
        };
        let trip_duration = trip_end_secs(trip)
            .map(|end| (end as i32 - base_start as i32).max(0))
            .unwrap_or(0);

        let start_time = base_start;
        if candidate_in_current_window(start_time as i32, trip_duration, service_seconds) {
            let key = format!("{}|{}|{}", trip.route_id, trip.id, start_time);
            if seen.insert(key) {
                candidates.push(CandidateTrip {
                    trip_id: trip.id.clone(),
                    route_id: trip.route_id.clone(),
                    start_time,
                    schedule_start_time: start_time,
                });
            }
        }
    }

    candidates
}

fn current_vehicle_sample(vehicle: &AnteaterExpressData, now: u64) -> PositionSample {
    PositionSample {
        timestamp: now,
        latitude: vehicle.Latitude,
        longitude: vehicle.Longitude,
        speed_mps: Some(vehicle.GroundSpeed * (1.0 / 3.6)),
        heading: Some(vehicle.Heading),
        transloc_route_id: vehicle.RouteID,
    }
}

fn append_position_sample(history: &mut VehicleHistory, vehicle: &AnteaterExpressData, now: u64) {
    if (history.last_transloc_route_id.is_some()
        && history.last_transloc_route_id != Some(vehicle.RouteID))
        || (history.last_seen != 0
            && now.saturating_sub(history.last_seen) > STOP_VISIT_SAMPLE_GAP_SECS)
        || history
            .loop_tracker
            .service_date
            .as_deref()
            .is_some_and(|date| date != la_start_date_string_from_epoch(now))
    {
        // Vehicle IDs can be reused or vehicles can be reassigned. Do not let a
        // route-5 history influence a future route-7 match for the same vehicle.
        history.positions.clear();
        history.stop_observations.clear();
        history.current_delay_secs = 0;
        history.assigned_trip_id = None;
        history.assigned_route_id = None;
        history.assigned_start_time = None;
        history.matched_stop_sequence = None;
        history.matched_stop_id = None;
        history.loop_tracker = LoopTracker::default();
    }

    let sample = current_vehicle_sample(vehicle, now);
    let should_push = history.positions.last().map_or(true, |last| {
        now.saturating_sub(last.timestamp) >= HISTORY_MIN_SAMPLE_INTERVAL_SECS
            || haversine_m(
                last.latitude as f64,
                last.longitude as f64,
                sample.latitude as f64,
                sample.longitude as f64,
            ) >= HISTORY_MIN_SAMPLE_DISTANCE_M
    });

    if should_push {
        history.positions.push(sample);
    }

    history.positions.retain(|sample| {
        sample.transloc_route_id == vehicle.RouteID
            && now.saturating_sub(sample.timestamp) <= HISTORY_MAX_AGE_SECS
    });

    if history.positions.len() > HISTORY_MAX_SAMPLES {
        let remove_count = history.positions.len() - HISTORY_MAX_SAMPLES;
        history.positions.drain(0..remove_count);
    }

    history.last_transloc_route_id = Some(vehicle.RouteID);
    history.last_seen = now;
    history.loop_tracker.service_date = Some(la_start_date_string_from_epoch(now));
}

fn stop_arrival_secs(stop_time: &StopTime) -> Option<u32> {
    stop_time.arrival_time.or(stop_time.departure_time)
}

fn stop_departure_secs(stop_time: &StopTime) -> Option<u32> {
    stop_time.departure_time.or(stop_time.arrival_time)
}

fn align_service_seconds(day_secs: i32, scheduled_secs: i32) -> i32 {
    [day_secs - 86_400, day_secs, day_secs + 86_400]
        .into_iter()
        .min_by_key(|candidate| (*candidate - scheduled_secs).abs())
        .unwrap_or(day_secs)
}

fn trip_assignment_matches(history: &VehicleHistory, trip_match: &TripMatch) -> bool {
    history.assigned_trip_id.as_deref() == Some(trip_match.trip_id.as_str())
        && history.assigned_route_id.as_deref() == Some(trip_match.route_id.as_str())
        && history.assigned_start_time == Some(trip_match.start_time)
}

fn stop_id_for_sequence(trip: &Trip, stop_sequence: u32) -> Option<String> {
    trip.stop_times
        .iter()
        .find(|stop_time| stop_time.stop_sequence as u32 == stop_sequence)
        .map(|stop_time| stop_time.stop.id.clone())
}

fn infer_stop_observation(
    history: &VehicleHistory,
    stop_time: &StopTime,
    trip_start_secs: u32,
    not_before_epoch_secs: Option<u64>,
) -> Option<StopObservation> {
    let scheduled_secs = stop_arrival_secs(stop_time)? as i32;
    let (Some(stop_latitude), Some(stop_longitude)) =
        (stop_time.stop.latitude, stop_time.stop.longitude)
    else {
        return None;
    };

    // Centre the history search around the delay we already believe this
    // vehicle has.  On loop routes the same physical stop can be visited again
    // roughly one headway later, so a wide schedule-only window can contain
    // points from two different laps.
    let expected_secs = scheduled_secs
        + history
            .current_delay_secs
            .clamp(-MAX_REASONABLE_DELAY_SECS, MAX_REASONABLE_DELAY_SECS);
    let mut nearby_samples: Vec<(&PositionSample, f64, i32)> = vec![];

    for sample in &history.positions {
        if sample.timestamp < history.loop_tracker.lap_started_at {
            continue;
        }
        let observed_day_secs = la_seconds_past_midnight_from_epoch(sample.timestamp) as i32;

        // Vehicle history intentionally survives trip changes so it can help
        // matching, but a stop observation must never reach backwards into the
        // previous lap.  Align the sample to this GTFS service day and reject
        // anything before the current trip instance started.
        let observed_trip_secs = align_service_seconds(observed_day_secs, trip_start_secs as i32);
        let scheduled_progress_secs = (scheduled_secs - trip_start_secs as i32).max(0) as f64;
        let minimum_progress_secs =
            (scheduled_progress_secs * STOP_OBSERVATION_MIN_RUNTIME_RATIO).round() as i32;
        if observed_trip_secs < trip_start_secs as i32 + minimum_progress_secs {
            continue;
        }

        // Stop observations are an ordered path through the trip, not a set of
        // independent nearest-neighbour matches.  A sample selected for this
        // stop must occur after the last accepted stop observation.
        if let Some(not_before_epoch_secs) = not_before_epoch_secs {
            if sample.timestamp < not_before_epoch_secs {
                continue;
            }
        }

        let observed_secs = align_service_seconds(observed_day_secs, expected_secs);
        let time_error_secs = (observed_secs - expected_secs).abs();
        if time_error_secs > STOP_OBSERVATION_TIME_WINDOW_SECS {
            continue;
        }

        let distance_m = haversine_m(
            sample.latitude as f64,
            sample.longitude as f64,
            stop_latitude,
            stop_longitude,
        );
        if distance_m <= STOP_OBSERVATION_FALLBACK_RADIUS_M {
            nearby_samples.push((sample, distance_m, time_error_secs));
        }
    }

    if nearby_samples.is_empty() {
        return None;
    }

    // Split points inside the stop geofence into distinct visits.  Previously
    // all points in the +/-45 minute window were put into one bucket and the
    // earliest point became the arrival while the latest became the departure.
    // For a loop this could combine two separate laps and produce an arrival
    // about one full loop early (for example, -31 minutes) while departure was
    // correctly around -5 minutes.
    let mut geofence_samples = nearby_samples
        .iter()
        .copied()
        .filter(|(_, distance_m, _)| *distance_m <= STOP_OBSERVATION_RADIUS_M)
        .collect::<Vec<_>>();
    geofence_samples.sort_by_key(|(sample, _, _)| sample.timestamp);

    let mut visit_candidates: Vec<(&PositionSample, f64, i32)> = vec![];
    let mut visit_start = 0_usize;
    while visit_start < geofence_samples.len() {
        let mut visit_end = visit_start + 1;
        while visit_end < geofence_samples.len()
            && geofence_samples[visit_end]
                .0
                .timestamp
                .saturating_sub(geofence_samples[visit_end - 1].0.timestamp)
                <= STOP_VISIT_SAMPLE_GAP_SECS
        {
            visit_end += 1;
        }

        // The event time for a completed stop is the GPS sample at which the
        // bus was physically closest to that stop.  Arrival and departure both
        // use this same observation because TransLoc only gives us positions,
        // not separate door-open/door-close events.
        if let Some(closest_in_visit) = geofence_samples[visit_start..visit_end]
            .iter()
            .copied()
            .min_by(|a, b| {
                a.1.partial_cmp(&b.1)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.2.cmp(&b.2))
            })
        {
            visit_candidates.push(closest_in_visit);
        }

        visit_start = visit_end;
    }

    let selected = if visit_candidates.is_empty() {
        // We did not get inside the tighter geofence.  Prefer the nearby point
        // from the expected visit, then use distance as a tie breaker.
        nearby_samples.iter().copied().min_by(|a, b| {
            a.2.cmp(&b.2)
                .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal))
        })
    } else {
        // When there are multiple visits to the same coordinates, select the
        // visit whose closest point is nearest to the expected schedule time.
        // Distance is only the tie breaker so an exceptionally close point
        // from the previous lap cannot beat the correct visit.
        visit_candidates.into_iter().min_by(|a, b| {
            a.2.cmp(&b.2)
                .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal))
        })
    }?;

    let (closest_sample, closest_distance_m, _) = selected;

    Some(StopObservation {
        stop_sequence: stop_time.stop_sequence as u32,
        stop_id: stop_time.stop.id.clone(),
        arrival_epoch_secs: closest_sample.timestamp,
        departure_epoch_secs: closest_sample.timestamp,
        closest_distance_m,
    })
}

fn update_stop_observations(
    history: &mut VehicleHistory,
    trip: &Trip,
    current_stop_sequence: Option<u32>,
    trip_start_secs: u32,
) {
    // The trip origin is also the previous trip's terminus on loop service.
    // A vehicle can sit there through the layover, so position history cannot
    // tell us when this trip "arrived" at its first stop.  Never turn that
    // previous-trip arrival into an early arrival/departure for this trip.
    let first_stop_sequence = trip
        .stop_times
        .first()
        .map(|stop_time| stop_time.stop_sequence as u32);
    let Some(current_stop_sequence) = current_stop_sequence else {
        return;
    };

    // Rebuild the completed-stop history as one monotonic sequence.  The old
    // implementation selected a best GPS point for every stop independently,
    // which allowed a point from an earlier lap (or an earlier pass near a
    // later stop) to become a -10/-20 minute "arrival" even though the bus had
    // already been observed farther along the current trip.
    let mut rebuilt_observations = Vec::new();
    let mut previous_observation: Option<(u64, u32)> = None;

    let samples: Vec<_> = history
        .positions
        .iter()
        .filter(|sample| sample.timestamp >= history.loop_tracker.lap_started_at)
        .cloned()
        .collect();
    let path = stop_path::match_stop_path(&samples, trip, trip_start_secs);
    let mut occurrence_history = history.clone();

    for (stop_index, stop_time) in trip.stop_times.iter().enumerate() {
        let stop_sequence = stop_time.stop_sequence as u32;
        if first_stop_sequence == Some(stop_sequence) || stop_sequence >= current_stop_sequence {
            continue;
        }

        let not_before_epoch_secs = previous_observation.and_then(
            |(previous_departure_epoch_secs, previous_scheduled_departure_secs)| {
                stop_arrival_secs(stop_time).map(|scheduled_arrival_secs| {
                    let scheduled_runtime_secs =
                        scheduled_arrival_secs.saturating_sub(previous_scheduled_departure_secs);
                    let minimum_runtime_secs = ((scheduled_runtime_secs as f64)
                        * STOP_OBSERVATION_MIN_RUNTIME_RATIO)
                        .ceil() as u64;

                    // Even when two GTFS stop times are equal, do not let one
                    // GPS sample satisfy two different stops.
                    previous_departure_epoch_secs.saturating_add(minimum_runtime_secs.max(1))
                })
            },
        );

        // Only the winning occurrence may claim this position. In particular,
        // an outbound sample cannot become an observation of a return stop.
        occurrence_history.positions = samples
            .iter()
            .zip(&path)
            .filter(|(_, matched)| **matched == Some(stop_index))
            .map(|(sample, _)| sample.clone())
            .collect();
        if let Some(observation) = infer_stop_observation(
            &occurrence_history,
            stop_time,
            trip_start_secs,
            not_before_epoch_secs,
        ) {
            if let Some(scheduled_departure_secs) = stop_departure_secs(stop_time) {
                previous_observation =
                    Some((observation.departure_epoch_secs, scheduled_departure_secs));
            }
            rebuilt_observations.push(observation);
        }
    }

    // Replacing rather than mutating in place also repairs bad observations
    // persisted by older builds on the very next successful update.
    history.stop_observations = rebuilt_observations;
}

fn observed_delay_secs(epoch_secs: u64, scheduled_secs: u32) -> i32 {
    let day_secs = la_seconds_past_midnight_from_epoch(epoch_secs) as i32;
    (align_service_seconds(day_secs, scheduled_secs as i32) - scheduled_secs as i32)
        .clamp(-MAX_REASONABLE_DELAY_SECS, MAX_REASONABLE_DELAY_SECS)
}

fn latest_observed_delay(history: &VehicleHistory, trip: &Trip, now: u64) -> Option<i32> {
    let observation = history
        .stop_observations
        .iter()
        .max_by_key(|observation| observation.departure_epoch_secs)?;

    if now.saturating_sub(observation.departure_epoch_secs) > CURRENT_DELAY_OBSERVATION_MAX_AGE_SECS
    {
        return None;
    }

    let stop_time = trip
        .stop_times
        .iter()
        .find(|stop_time| stop_time.stop_sequence as u32 == observation.stop_sequence)?;
    let scheduled_secs = stop_departure_secs(stop_time)?;
    Some(observed_delay_secs(
        observation.departure_epoch_secs,
        scheduled_secs,
    ))
}

fn recent_runtime_ratio(history: &VehicleHistory, trip: &Trip) -> f64 {
    let mut observations = history
        .stop_observations
        .iter()
        .filter_map(|observation| {
            let stop_time = trip
                .stop_times
                .iter()
                .find(|stop_time| stop_time.stop_sequence as u32 == observation.stop_sequence)?;
            Some((
                observation.stop_sequence,
                stop_arrival_secs(stop_time)?,
                observation.arrival_epoch_secs,
            ))
        })
        .collect::<Vec<_>>();
    observations.sort_by_key(|(sequence, _, _)| *sequence);

    let start = observations.len().saturating_sub(5);
    let recent = &observations[start..];
    let mut weighted_ratio_sum = 0.0;
    let mut total_weight = 0.0;

    for (index, pair) in recent.windows(2).enumerate() {
        let scheduled_delta = pair[1].1 as i64 - pair[0].1 as i64;
        let actual_delta = pair[1].2 as i64 - pair[0].2 as i64;
        if scheduled_delta < 30 || actual_delta <= 0 {
            continue;
        }

        let ratio = (actual_delta as f64 / scheduled_delta as f64)
            .clamp(PREDICTION_RUNTIME_RATIO_MIN, PREDICTION_RUNTIME_RATIO_MAX);
        let weight = (index + 1) as f64;
        weighted_ratio_sum += ratio * weight;
        total_weight += weight;
    }

    if total_weight == 0.0 {
        1.0
    } else {
        (weighted_ratio_sum / total_weight)
            .clamp(PREDICTION_RUNTIME_RATIO_MIN, PREDICTION_RUNTIME_RATIO_MAX)
    }
}

fn apply_scheduled_recovery(delay_secs: f64, stop_time: &StopTime) -> f64 {
    if delay_secs <= 0.0 {
        return delay_secs;
    }

    let (Some(arrival), Some(departure)) = (stop_time.arrival_time, stop_time.departure_time)
    else {
        return delay_secs;
    };
    let recovery = (departure as i32 - arrival as i32 - PREDICTION_MIN_DWELL_SECS).max(0);
    delay_secs - delay_secs.min(recovery as f64)
}

fn predicted_delay_for_stop(
    history: &VehicleHistory,
    trip: &Trip,
    target_stop_sequence: u32,
    departure_event: bool,
) -> i32 {
    if history.loop_tracker.terminal.is_some() {
        return 0;
    }
    let Some(current_sequence) = history.matched_stop_sequence else {
        return history.current_delay_secs;
    };
    let Some(current_index) = trip
        .stop_times
        .iter()
        .position(|stop_time| stop_time.stop_sequence as u32 == current_sequence)
    else {
        return history.current_delay_secs;
    };
    let Some(target_index) = trip
        .stop_times
        .iter()
        .position(|stop_time| stop_time.stop_sequence as u32 == target_stop_sequence)
    else {
        return history.current_delay_secs;
    };

    if target_index <= current_index {
        return history.current_delay_secs;
    }

    let runtime_ratio = recent_runtime_ratio(history, trip);
    let mut delay = history.current_delay_secs as f64;
    let mut scheduled_horizon_secs = 0.0;

    for next_index in (current_index + 1)..=target_index {
        let previous_stop = &trip.stop_times[next_index - 1];
        let next_stop = &trip.stop_times[next_index];

        if next_index - 1 > current_index {
            delay = apply_scheduled_recovery(delay, previous_stop);
        }

        let (Some(previous_departure), Some(next_arrival)) = (
            stop_departure_secs(previous_stop),
            stop_arrival_secs(next_stop),
        ) else {
            continue;
        };
        let scheduled_runtime = (next_arrival as i64 - previous_departure as i64).max(0) as f64;
        scheduled_horizon_secs += scheduled_runtime;
        let trend_weight = 1.0 / (1.0 + scheduled_horizon_secs / PREDICTION_TREND_DECAY_SECS);
        delay += scheduled_runtime * (runtime_ratio - 1.0) * trend_weight;
    }

    if departure_event {
        delay = apply_scheduled_recovery(delay, &trip.stop_times[target_index]);
    }

    (delay.round() as i32).clamp(-MAX_REASONABLE_DELAY_SECS, MAX_REASONABLE_DELAY_SECS)
}

fn prediction_uncertainty_secs(
    history: &VehicleHistory,
    trip: &Trip,
    target_stop_sequence: u32,
) -> i32 {
    let Some(current_sequence) = history.matched_stop_sequence else {
        return 90;
    };
    let current_index = trip
        .stop_times
        .iter()
        .position(|stop_time| stop_time.stop_sequence as u32 == current_sequence);
    let target_index = trip
        .stop_times
        .iter()
        .position(|stop_time| stop_time.stop_sequence as u32 == target_stop_sequence);

    match (current_index, target_index) {
        (Some(current), Some(target)) if target >= current => {
            (30 + ((target - current) as i32 * 15)).min(180)
        }
        _ => 90,
    }
}

fn same_stop_pattern(a: &Trip, b: &Trip) -> bool {
    a.route_id == b.route_id
        && a.stop_times.len() == b.stop_times.len()
        && a.stop_times
            .iter()
            .zip(&b.stop_times)
            .all(|(a, b)| a.stop_sequence == b.stop_sequence && a.stop.id == b.stop.id)
}

fn update_vehicle_history_for_match(
    history: &mut VehicleHistory,
    trip: &Trip,
    trip_match: &TripMatch,
    now: u64,
) {
    let same_assignment = trip_assignment_matches(history, trip_match);
    if history.assigned_trip_id.is_some() && !same_assignment {
        history.stop_observations.clear();
        history.matched_stop_sequence = None;
        history.matched_stop_id = None;
    }

    if !same_assignment {
        let temporal_correction = history.loop_tracker.departed_terminal
            && history.assigned_route_id.as_deref() == Some(trip.route_id.as_str())
            && history.loop_tracker.terminal.is_none();
        if !temporal_correction {
            history.loop_tracker.begin_assignment(now);
        }
        // Recenter observation selection on this instance, not a persisted
        // -20-minute estimate from the displaced instance.
        history.current_delay_secs = trip_match.delay_secs;
    }

    if history.loop_tracker.terminal.is_some() {
        // The terminal arrival belongs to the previous trip. Publish the next
        // trip at its origin, on time, throughout this single terminal visit.
        history.stop_observations.clear();
        history.current_delay_secs = 0;
        history.assigned_trip_id = Some(trip_match.trip_id.clone());
        history.assigned_route_id = Some(trip_match.route_id.clone());
        history.assigned_start_time = Some(trip_match.start_time);
        history.matched_stop_sequence = trip.stop_times.first().map(|st| st.stop_sequence);
        history.matched_stop_id = trip.stop_times.first().map(|st| st.stop.id.clone());
        return;
    }

    let current_stop_sequence = if same_assignment {
        match (
            history.matched_stop_sequence,
            trip_match.current_stop_sequence,
        ) {
            (Some(previous), Some(current)) => Some(previous.max(current)),
            (Some(previous), None) => Some(previous),
            (None, current) => current,
        }
    } else {
        trip_match.current_stop_sequence
    };

    update_stop_observations(history, trip, current_stop_sequence, trip_match.start_time);

    history.current_delay_secs =
        latest_observed_delay(history, trip, now).unwrap_or(trip_match.delay_secs);
    history.assigned_trip_id = Some(trip_match.trip_id.clone());
    history.assigned_route_id = Some(trip_match.route_id.clone());
    history.assigned_start_time = Some(trip_match.start_time);
    history.matched_stop_sequence = current_stop_sequence;
    history.matched_stop_id = current_stop_sequence
        .and_then(|sequence| stop_id_for_sequence(trip, sequence))
        .or_else(|| trip_match.stop_id.clone());
}

fn stop_match_for_sample(
    sample: &PositionSample,
    trip: &Trip,
    stop_index: usize,
    base_start_secs: i32,
    candidate_start_secs: i32,
    observed_secs: i32,
) -> Option<StopMatch> {
    let stop_time = trip.stop_times.get(stop_index)?;
    let template_stop_secs = stop_time_secs(stop_time)?;
    let scheduled_secs = candidate_start_secs + template_stop_secs as i32 - base_start_secs;
    let aligned_observed_secs = align_service_seconds(observed_secs, scheduled_secs);
    let distance_m = haversine_m(
        sample.latitude as f64,
        sample.longitude as f64,
        stop_time.stop.latitude?,
        stop_time.stop.longitude?,
    );
    // Preserve the existing candidate-trip ranking scale after decoding the
    // occurrence using the complete GPS path.
    Some(StopMatch {
        stop_sequence: stop_time.stop_sequence,
        stop_id: stop_time.stop.id.clone(),
        distance_m,
        scheduled_secs,
        observed_secs: aligned_observed_secs,
    })
}

fn score_candidate_trip(
    candidate: &CandidateTrip,
    trip: &Trip,
    history: Option<&VehicleHistory>,
    vehicle: &AnteaterExpressData,
    now: u64,
) -> Option<TripMatch> {
    let base_start_secs = trip_start_secs(trip)? as i32;
    let mut samples: Vec<PositionSample> = history
        .map(|history| {
            let mut samples = history
                .positions
                .iter()
                .rev()
                .filter(|sample| {
                    sample.transloc_route_id == vehicle.RouteID
                        && sample.timestamp >= history.loop_tracker.lap_started_at
                        && now.saturating_sub(sample.timestamp) <= MATCH_SAMPLE_MAX_AGE_SECS
                })
                .cloned()
                .collect::<Vec<_>>();
            samples.reverse();
            samples
        })
        .unwrap_or_default();

    // Always include the latest point even when it was not persisted because it
    // arrived less than HISTORY_MIN_SAMPLE_INTERVAL_SECS after the last sample.
    samples.push(current_vehicle_sample(vehicle, now));

    // Collapse repeated polls to the closest physical observation of each
    // occurrence. A long dwell must not outweigh the rest of the lap.
    let mut events: HashMap<usize, (PositionSample, StopMatch)> = HashMap::new();
    let mut newest_match: Option<(u64, StopMatch)> = None;
    let path = stop_path::match_stop_path(&samples, trip, candidate.start_time);
    for (sample, stop_index) in samples.into_iter().zip(path) {
        let Some(stop_index) = stop_index else {
            continue;
        };
        let observed_secs = la_seconds_past_midnight_from_epoch(sample.timestamp) as i32;
        let Some(stop_match) = stop_match_for_sample(
            &sample,
            trip,
            stop_index,
            base_start_secs,
            candidate.start_time as i32,
            observed_secs,
        ) else {
            continue;
        };
        if newest_match
            .as_ref()
            .is_none_or(|(timestamp, _)| sample.timestamp >= *timestamp)
        {
            newest_match = Some((sample.timestamp, stop_match.clone()));
        }
        if stop_match.distance_m <= STOP_OBSERVATION_FALLBACK_RADIUS_M {
            let replace = events
                .get(&stop_index)
                .is_none_or(|(_, old)| stop_match.distance_m < old.distance_m);
            if replace {
                events.insert(stop_index, (sample, stop_match));
            }
        }
    }
    let mut residuals = Vec::new();
    let mut geographic_cost = 0.0;
    let origin_departure = history.and_then(|h| h.loop_tracker.origin_departure_epoch);
    for (index, (sample, matched)) in &events {
        if *index != 0 || origin_departure.is_none() {
            residuals.push((
                sample.timestamp,
                matched.observed_secs - matched.scheduled_secs,
            ));
        }
        geographic_cost += matched.distance_m / 50.0;
    }
    // The start and finish share coordinates but have different physical
    // timestamps. The observed origin departure anchors the timetable instance;
    // it survives temporal reassignment and is never taken from a return visit.
    if let Some(departure) = origin_departure {
        let observed = align_service_seconds(
            la_seconds_past_midnight_from_epoch(departure) as i32,
            candidate.start_time as i32,
        );
        residuals.push((departure, observed - candidate.start_time as i32));
    }
    if residuals.is_empty() {
        let (_, newest) = newest_match.as_ref()?;
        residuals.push((now, newest.observed_secs - newest.scheduled_secs));
        geographic_cost = newest.distance_m / 50.0;
    }
    // Symmetric absolute error: -9 minutes loses to +1 minute on a 10-minute
    // headway. No clamping here: a grossly wrong instance must remain expensive.
    let total_weight: f64 = residuals
        .iter()
        .map(|(ts, _)| 1.0 / (1.0 + now.saturating_sub(*ts) as f64 / 600.0))
        .sum();
    let temporal_cost: f64 = residuals
        .iter()
        .map(|(ts, delta)| delta.abs() as f64 / (1.0 + now.saturating_sub(*ts) as f64 / 600.0))
        .sum::<f64>()
        / total_weight;
    let mut average_score = temporal_cost / 45.0 + geographic_cost / events.len().max(1) as f64;
    if history.is_some_and(|h| {
        h.assigned_trip_id.as_deref() == Some(candidate.trip_id.as_str())
            && h.assigned_start_time == Some(candidate.start_time)
    }) {
        // A fixed five-second preference resolves near ties without preserving
        // a large early error through multiplicative hysteresis.
        average_score = (average_score - 5.0 / 45.0).max(0.0);
    }
    let mut delays: Vec<_> = residuals.iter().map(|(_, delta)| *delta).collect();
    delays.sort_unstable();
    let delay_secs =
        delays[delays.len() / 2].clamp(-MAX_REASONABLE_DELAY_SECS, MAX_REASONABLE_DELAY_SECS);

    let current_stop_sequence = newest_match.as_ref().map(|(_, m)| m.stop_sequence);
    let stop_id = newest_match.as_ref().map(|(_, m)| m.stop_id.clone());

    Some(TripMatch {
        trip_id: candidate.trip_id.clone(),
        route_id: candidate.route_id.clone(),
        start_time: candidate.start_time,
        schedule_start_time: candidate.schedule_start_time,
        score: average_score,
        delay_secs,
        current_stop_sequence,
        stop_id,
    })
}

fn rank_trip_matches_for_vehicle(
    vehicle: &AnteaterExpressData,
    history: Option<&VehicleHistory>,
    gtfs: &Gtfs,
    now: u64,
    service_seconds: u32,
) -> Vec<TripMatch> {
    if let Some(history) = history {
        if let Some(matches) = terminal_trip_matches(vehicle, history, gtfs, now) {
            return matches;
        }
    }
    let mut ranked = candidate_trip_instances(vehicle.RouteID, gtfs, service_seconds, now)
        .into_iter()
        .filter(|candidate| {
            let assigned = history
                .filter(|h| h.loop_tracker.departed_terminal)
                .and_then(|h| h.assigned_trip_id.as_ref())
                .and_then(|id| gtfs.trips.get(id));
            assigned.is_none_or(|assigned| {
                gtfs.trips
                    .get(&candidate.trip_id)
                    .is_some_and(|trip| same_stop_pattern(assigned, trip))
            })
        })
        .filter_map(|candidate| {
            gtfs.trips
                .get(&candidate.trip_id)
                .and_then(|trip| score_candidate_trip(&candidate, trip, history, vehicle, now))
        })
        .collect::<Vec<_>>();

    ranked.sort_by(|a, b| {
        a.score
            .total_cmp(&b.score)
            .then_with(|| a.instance_key().cmp(&b.instance_key()))
    });
    ranked
}

fn select_unique_trip_matches(
    vehicles: &[AnteaterExpressData],
    history: &HashMap<i16, VehicleHistory>,
    gtfs: &Gtfs,
    now: u64,
) -> HashMap<i16, TripMatch> {
    let service_seconds = la_seconds_past_midnight_from_epoch(now);
    let mut candidates: Vec<_> = vehicles
        .iter()
        .map(|vehicle| {
            (
                vehicle.VehicleID,
                rank_trip_matches_for_vehicle(
                    vehicle,
                    history.get(&vehicle.VehicleID),
                    gtfs,
                    now,
                    service_seconds,
                ),
            )
        })
        .collect();
    // A waiting successor is a committed terminal event. Keep that physical
    // commitment while optimizing all flexible running/initial assignments.
    let mut committed = HashMap::new();
    let mut reserved = HashSet::new();
    for (id, matches) in &candidates {
        if let Some(h) = history
            .get(id)
            .filter(|h| h.loop_tracker.terminal.is_some())
        {
            if let Some(matched) = matches.iter().find(|m| trip_assignment_matches(h, m)) {
                if reserved.insert(matched.instance_key()) {
                    committed.insert(*id, matched.clone());
                }
            }
        }
    }
    candidates.retain(|(id, _)| !committed.contains_key(id));
    for (_, matches) in &mut candidates {
        matches.retain(|m| !reserved.contains(&m.instance_key()));
    }
    committed.extend(global_assignment::assign(candidates));
    committed
}

fn current_vehicle_position(vehicle: &AnteaterExpressData) -> Position {
    Position {
        latitude: vehicle.Latitude,
        longitude: vehicle.Longitude,
        bearing: Some(vehicle.Heading),
        odometer: None,
        speed: Some(vehicle.GroundSpeed * (1.0 / 3.6)),
    }
}

fn stop_time_updates_for_match(
    trip: &Trip,
    trip_match: &TripMatch,
    vehicle_history: Option<&VehicleHistory>,
    midnight_epoch: i64,
) -> Vec<gtfs_realtime::trip_update::StopTimeUpdate> {
    let mut updates = vec![];
    use gtfs_realtime::trip_update::StopTimeEvent;
    use gtfs_realtime::trip_update::StopTimeUpdate;

    let first_stop_sequence = trip
        .stop_times
        .first()
        .map(|stop_time| stop_time.stop_sequence as u32);

    for stop_time in &trip.stop_times {
        let seq = stop_time.stop_sequence as u32;
        let is_first_stop = first_stop_sequence == Some(seq);
        let observation = if is_first_stop {
            None
        } else {
            vehicle_history.and_then(|history| {
                history
                    .stop_observations
                    .iter()
                    .find(|observation| observation.stop_sequence == seq)
            })
        };
        let current_sequence = vehicle_history
            .and_then(|history| history.matched_stop_sequence)
            .or(trip_match.current_stop_sequence);

        let waiting_at_terminal =
            vehicle_history.is_some_and(|history| history.loop_tracker.terminal.is_some());
        let (arrival, departure) = if is_first_stop || waiting_at_terminal {
            // Waiting at the terminus publishes the entire upcoming trip on
            // time. Its origin must never inherit the previous lap's arrival.
            let arrival = stop_time.arrival_time.map(|time| StopTimeEvent {
                delay: Some(0),
                time: Some(midnight_epoch + time as i64),
                uncertainty: Some(0),
                scheduled_time: None,
            });
            let departure = stop_time.departure_time.map(|time| StopTimeEvent {
                delay: Some(0),
                time: Some(midnight_epoch + time as i64),
                uncertainty: Some(0),
                scheduled_time: None,
            });
            (arrival, departure)
        } else if let Some(observation) = observation {
            let arrival = stop_time.arrival_time.map(|time| StopTimeEvent {
                delay: Some(observed_delay_secs(observation.arrival_epoch_secs, time)),
                time: Some(observation.arrival_epoch_secs as i64),
                uncertainty: Some(0),
                scheduled_time: None,
            });
            let departure = stop_time.departure_time.map(|time| StopTimeEvent {
                delay: Some(observed_delay_secs(observation.departure_epoch_secs, time)),
                time: Some(observation.departure_epoch_secs as i64),
                uncertainty: Some(0),
                scheduled_time: None,
            });
            (arrival, departure)
        } else if current_sequence
            .map(|current| seq >= current)
            .unwrap_or(true)
        {
            let uncertainty = vehicle_history
                .map(|history| prediction_uncertainty_secs(history, trip, seq))
                .unwrap_or(90);
            let arrival = stop_time.arrival_time.map(|time| {
                let delay = vehicle_history
                    .map(|history| predicted_delay_for_stop(history, trip, seq, false))
                    .unwrap_or(trip_match.delay_secs);
                StopTimeEvent {
                    delay: Some(delay),
                    time: Some(midnight_epoch + time as i64 + delay as i64),
                    uncertainty: Some(uncertainty),
                    scheduled_time: None,
                }
            });
            let departure = stop_time.departure_time.map(|time| {
                let delay = vehicle_history
                    .map(|history| predicted_delay_for_stop(history, trip, seq, true))
                    .unwrap_or(trip_match.delay_secs);
                StopTimeEvent {
                    delay: Some(delay),
                    time: Some(midnight_epoch + time as i64 + delay as i64),
                    uncertainty: Some(uncertainty),
                    scheduled_time: None,
                }
            });
            (arrival, departure)
        } else {
            continue;
        };

        let departure = if is_first_stop && !waiting_at_terminal {
            vehicle_history
                .and_then(|history| history.loop_tracker.origin_departure_epoch)
                .zip(stop_time.departure_time)
                .map(|(observed, scheduled)| StopTimeEvent {
                    delay: Some(observed_delay_secs(observed, scheduled)),
                    time: Some(observed as i64),
                    uncertainty: Some(0),
                    scheduled_time: None,
                })
                .or(departure)
        } else {
            departure
        };

        updates.push(StopTimeUpdate {
            stop_sequence: Some(seq),
            stop_id: Some(stop_time.stop.id.clone()),
            arrival,
            departure,
            departure_occupancy_status: None,
            schedule_relationship: None,
            stop_time_properties: None,
        });
    }
    updates
}

async fn update_feeds(state: Arc<AppState>) {
    let mut last_history_save = 0_u64;

    loop {
        // Fetch new json.
        match reqwest::get(
            "https://ucirvine.transloc.com/Services/JSONPRelay.svc/GetMapVehiclePoints",
        )
        .await
        {
            Ok(res) => {
                if let Ok(text) = res.text().await {
                    if let Ok(data) = serde_json::from_str::<Vec<AnteaterExpressData>>(&text) {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap()
                            .as_secs();

                        let start_date_str = la_start_date_string_from_epoch(now);
                        let midnight_epoch = la_midnight_epoch_secs(now);
                        let mut positions = vec![];
                        let mut trip_updates = vec![];
                        let mut history_snapshot_to_save: Option<HashMap<i16, VehicleHistory>> =
                            None;

                        {
                            let mut history_write = state.history.write().await;

                            for vehicle in &data {
                                let v_hist = history_write
                                    .entry(vehicle.VehicleID)
                                    .or_insert_with(VehicleHistory::default);
                                append_position_sample(v_hist, vehicle, now);
                                prepare_loop_assignment(v_hist, vehicle, &state.gtfs, now);
                            }

                            history_write.retain(|_, history| {
                                now.saturating_sub(history.last_seen) <= HISTORY_MAX_AGE_SECS * 6
                            });

                            let trip_matches = select_unique_trip_matches(
                                &data,
                                &*history_write,
                                &state.gtfs,
                                now,
                            );

                            for vehicle in &data {
                                if let Some(v_hist) = history_write.get_mut(&vehicle.VehicleID) {
                                    if let Some(trip_match) = trip_matches.get(&vehicle.VehicleID) {
                                        if let Some(trip) =
                                            state.gtfs.trips.get(&trip_match.trip_id)
                                        {
                                            update_vehicle_history_for_match(
                                                v_hist, trip, trip_match, now,
                                            );
                                        } else {
                                            v_hist.current_delay_secs = trip_match.delay_secs;
                                            v_hist.assigned_trip_id =
                                                Some(trip_match.trip_id.clone());
                                            v_hist.assigned_route_id =
                                                Some(trip_match.route_id.clone());
                                            v_hist.assigned_start_time =
                                                Some(trip_match.start_time);
                                            v_hist.matched_stop_sequence =
                                                trip_match.current_stop_sequence;
                                            v_hist.matched_stop_id = trip_match.stop_id.clone();
                                        }
                                    } else {
                                        v_hist.current_delay_secs = 0;
                                        v_hist.stop_observations.clear();
                                        v_hist.assigned_trip_id = None;
                                        v_hist.assigned_route_id = None;
                                        v_hist.assigned_start_time = None;
                                        v_hist.matched_stop_sequence = None;
                                        v_hist.matched_stop_id = None;
                                    }
                                }
                            }

                            for vehicle in &data {
                                let trip_match = trip_matches.get(&vehicle.VehicleID);
                                let gtfs_route_id = trip_match
                                    .map(|matched| matched.route_id.clone())
                                    .unwrap_or_else(|| vehicle.RouteID.to_string());

                                let trip_desc = TripDescriptor {
                                    trip_id: trip_match.map(|matched| matched.trip_id.clone()),
                                    route_id: Some(gtfs_route_id),
                                    direction_id: Some(0),
                                    start_time: trip_match.map(|matched| {
                                        format_gtfs_time(matched.schedule_start_time)
                                    }),
                                    start_date: Some(start_date_str.clone()),
                                    schedule_relationship: None,
                                    modified_trip: None,
                                };

                                let vehicle_desc = VehicleDescriptor {
                                    id: Some(vehicle.VehicleID.to_string()),
                                    label: Some(vehicle.Name.clone()),
                                    license_plate: None,
                                    wheelchair_accessible: None,
                                };

                                let current_pos = current_vehicle_position(vehicle);
                                let vehicle_history = history_write.get(&vehicle.VehicleID);
                                let mut stop_time_updates = vec![];

                                if let Some(trip_match) = trip_match {
                                    if let Some(trip) = state.gtfs.trips.get(&trip_match.trip_id) {
                                        stop_time_updates = stop_time_updates_for_match(
                                            trip,
                                            trip_match,
                                            vehicle_history,
                                            midnight_epoch,
                                        );
                                    }
                                }

                                positions.push(FeedEntity {
                                    id: format!("pos_{}", vehicle.VehicleID),
                                    is_deleted: Some(false),
                                    trip_update: None,
                                    vehicle: Some(VehiclePosition {
                                        trip: Some(trip_desc.clone()),
                                        vehicle: Some(vehicle_desc.clone()),
                                        position: Some(current_pos),
                                        current_stop_sequence: vehicle_history
                                            .and_then(|history| history.matched_stop_sequence)
                                            .or_else(|| {
                                                trip_match.and_then(|matched| {
                                                    matched.current_stop_sequence
                                                })
                                            }),
                                        stop_id: vehicle_history
                                            .and_then(|history| history.matched_stop_id.clone())
                                            .or_else(|| {
                                                trip_match
                                                    .and_then(|matched| matched.stop_id.clone())
                                            }),
                                        current_status: vehicle_history
                                            .filter(|history| {
                                                history.loop_tracker.terminal.is_some()
                                                    && (0.0..1.0).contains(&vehicle.GroundSpeed)
                                            })
                                            .map(|_| VehicleStopStatus::StoppedAt as i32),
                                        timestamp: Some(now),
                                        congestion_level: None,
                                        occupancy_status: None,
                                        occupancy_percentage: None,
                                        multi_carriage_details: vec![],
                                    }),
                                    alert: None,
                                    shape: None,
                                    stop: None,
                                    trip_modifications: None,
                                });

                                if let Some(trip_match) = trip_match {
                                    trip_updates.push(FeedEntity {
                                        id: format!("tu_{}", vehicle.VehicleID),
                                        is_deleted: Some(false),
                                        trip_update: Some(TripUpdate {
                                            trip: trip_desc,
                                            vehicle: Some(vehicle_desc),
                                            stop_time_update: stop_time_updates,
                                            timestamp: Some(now),
                                            delay: Some(
                                                vehicle_history
                                                    .map(|history| history.current_delay_secs)
                                                    .unwrap_or(trip_match.delay_secs),
                                            ),
                                            trip_properties: None,
                                        }),
                                        vehicle: None,
                                        alert: None,
                                        shape: None,
                                        stop: None,
                                        trip_modifications: None,
                                    });
                                }
                            }

                            if now.saturating_sub(last_history_save) >= HISTORY_SAVE_INTERVAL_SECS {
                                history_snapshot_to_save = Some(history_write.clone());
                                last_history_save = now;
                            }
                        }

                        if let Some(history_snapshot) = history_snapshot_to_save {
                            save_history_to_disk(&history_snapshot).await;
                        }

                        let header = FeedHeader {
                            gtfs_realtime_version: String::from("2.0"),
                            incrementality: None,
                            timestamp: Some(now),
                            feed_version: None,
                        };

                        let pos_feed = FeedMessage {
                            header: header.clone(),
                            entity: positions,
                        };
                        let t_updates_feed = FeedMessage {
                            header,
                            entity: trip_updates,
                        };

                        *state.positions_feed.write().await = pos_feed.encode_to_vec();
                        *state.trip_updates_feed.write().await = t_updates_feed.encode_to_vec();
                    }
                }
            }
            Err(e) => {
                eprintln!("Error fetching bus data: {}", e);
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn handle_vehicle_positions(State(state): State<Arc<AppState>>) -> axum::response::Response {
    let bytes = state.positions_feed.read().await.clone();
    axum::response::Response::builder()
        .header("Content-Type", "application/octet-stream")
        .body(axum::body::Body::from(bytes))
        .unwrap()
}

async fn handle_trip_updates(State(state): State<Arc<AppState>>) -> axum::response::Response {
    let bytes = state.trip_updates_feed.read().await.clone();
    axum::response::Response::builder()
        .header("Content-Type", "application/octet-stream")
        .body(axum::body::Body::from(bytes))
        .unwrap()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let gtfs_url = "https://ucirvine.transloc.com/Secure/Admin/Reports/GTFSDownload.aspx";
    let mut gtfs = Gtfs::from_url_async(gtfs_url).await.unwrap_or_default();

    let gtfs = redo_anteater_express_gtfs(gtfs);

    let history = load_history_from_disk().await;

    let state = Arc::new(AppState {
        gtfs,
        positions_feed: RwLock::new(vec![]),
        trip_updates_feed: RwLock::new(vec![]),
        history: RwLock::new(history),
    });

    let state_clone = state.clone();
    tokio::spawn(async move {
        update_feeds(state_clone).await;
    });

    let app = Router::new()
        .route("/vehicle_positions", get(handle_vehicle_positions))
        .route("/trip_updates", get(handle_trip_updates))
        .with_state(state);

    let port = std::env::var("PORT").unwrap_or_else(|_| "3000".to_string());
    let addr = format!("0.0.0.0:{}", port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("Listening on {}", addr);
    axum::serve(listener, app).await?;

    Ok(())
}

#[cfg(test)]
mod jiff_regressions {
    use super::*;
    fn epoch(value: &str) -> u64 {
        value.parse::<Timestamp>().unwrap().as_second() as u64
    }
    #[test]
    fn noon_based_service_anchor_survives_both_dst_transitions() {
        assert_eq!(
            la_midnight_epoch_secs(epoch("2026-03-08T19:00:00Z")),
            epoch("2026-03-08T07:00:00Z") as i64
        );
        assert_eq!(
            la_midnight_epoch_secs(epoch("2026-11-01T20:00:00Z")),
            epoch("2026-11-01T08:00:00Z") as i64
        );
        assert_eq!(
            la_start_date_string_from_epoch(epoch("2026-07-01T06:30:00Z")),
            "20260630"
        );
        assert_eq!(
            la_seconds_past_midnight_from_epoch(epoch("2026-07-01T06:30:00Z")),
            23 * 3600 + 30 * 60
        );
    }
}

#[cfg(test)]
mod gtfs_realtime_compatibility {
    use super::*;

    #[test]
    fn scheduled_stop_updates_round_trip_with_prost_014() {
        let trip = Trip {
            id: "trip-1".into(),
            route_id: "route-1".into(),
            stop_times: vec![StopTime {
                stop: Arc::new(gtfs_structures::Stop {
                    id: "stop-1".into(),
                    ..Default::default()
                }),
                stop_sequence: 10,
                arrival_time: Some(25 * 3600),
                departure_time: Some(25 * 3600 + 30),
                ..Default::default()
            }],
            ..Default::default()
        };
        let matched = TripMatch {
            trip_id: trip.id.clone(),
            route_id: trip.route_id.clone(),
            start_time: 25 * 3600,
            schedule_start_time: 25 * 3600,
            score: 0.0,
            delay_secs: 0,
            current_stop_sequence: Some(10),
            stop_id: Some("stop-1".into()),
        };
        let midnight = 1_800_000_000_i64;
        let updates = stop_time_updates_for_match(&trip, &matched, None, midnight);
        assert_eq!(updates.len(), 1);
        let feed = FeedMessage {
            header: FeedHeader {
                gtfs_realtime_version: "2.0".into(),
                timestamp: Some(midnight as u64),
                ..Default::default()
            },
            entity: vec![FeedEntity {
                id: "tu_1".into(),
                trip_update: Some(TripUpdate {
                    trip: TripDescriptor {
                        trip_id: Some(trip.id),
                        route_id: Some(trip.route_id),
                        start_time: Some(format_gtfs_time(matched.schedule_start_time)),
                        ..Default::default()
                    },
                    stop_time_update: updates,
                    ..Default::default()
                }),
                ..Default::default()
            }],
        };
        let decoded = FeedMessage::decode(feed.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded, feed);
        let update = decoded.entity[0].trip_update.as_ref().unwrap();
        assert_eq!(update.trip.start_time.as_deref(), Some("25:00:00"));
        let stop = &update.stop_time_update[0];
        assert_eq!(stop.stop_sequence, Some(10));
        assert_eq!(stop.stop_id.as_deref(), Some("stop-1"));
        let arrival = stop.arrival.as_ref().unwrap();
        assert_eq!(arrival.time, Some(midnight + 25 * 3600));
        assert_eq!(arrival.delay, Some(0));
        assert_eq!(arrival.scheduled_time, None);
        assert_eq!(stop.departure.as_ref().unwrap().time, Some(midnight + 25 * 3600 + 30));
        assert_eq!(decoded.header.feed_version, None);
    }
}
