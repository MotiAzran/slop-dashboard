//! Where this computer is, from the operating system, which asks the user for permission.

use crate::weather::Point;

/// Calls `done` once the location is known or can't be found. Only call it on the main thread.
pub fn find(done: impl Fn(Result<Point, String>) + Send + 'static) {
    #[cfg(target_os = "macos")]
    mac::find(Box::new(done));
    #[cfg(not(target_os = "macos"))]
    std::thread::spawn(move || done(system::find()));
}

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::RefCell;

    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2::{AnyThread, DefinedClass, define_class, msg_send};
    use objc2_core_location::{
        CLAuthorizationStatus, CLLocation, CLLocationManager, CLLocationManagerDelegate,
    };
    use objc2_foundation::{NSArray, NSBundle, NSError, NSObject, NSObjectProtocol};

    use super::Point;

    type Done = Box<dyn Fn(Result<Point, String>)>;

    thread_local! {
        /// The manager only has a weak reference to its delegate, and stops when it is dropped.
        static RUNNING: RefCell<Option<(Retained<CLLocationManager>, Retained<Delegate>)>> =
            const { RefCell::new(None) };
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements, and `Delegate` doesn't implement `Drop`.
        #[unsafe(super(NSObject))]
        #[ivars = Done]
        struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}

        unsafe impl CLLocationManagerDelegate for Delegate {
            /// Also called right after the manager gets its delegate.
            #[unsafe(method(locationManagerDidChangeAuthorization:))]
            fn authorization_changed(&self, manager: &CLLocationManager) {
                match unsafe { manager.authorizationStatus() } {
                    CLAuthorizationStatus::NotDetermined => unsafe {
                        manager.requestWhenInUseAuthorization()
                    },
                    CLAuthorizationStatus::Denied | CLAuthorizationStatus::Restricted => {
                        self.ivars()(Err("Slop Meter isn't allowed to use your location. You can allow it in System Settings, under Privacy & Security, Location Services.".into()));
                    }
                    _ => unsafe { manager.requestLocation() },
                }
            }

            #[unsafe(method(locationManager:didUpdateLocations:))]
            fn updated(&self, _: &CLLocationManager, locations: &NSArray<CLLocation>) {
                if let Some(location) = locations.lastObject() {
                    let at = unsafe { location.coordinate() };
                    self.ivars()(Ok(Point::new(at.latitude, at.longitude)));
                }
            }

            #[unsafe(method(locationManager:didFailWithError:))]
            fn failed(&self, _: &CLLocationManager, error: &NSError) {
                self.ivars()(Err(format!(
                    "Slop Meter couldn't find your location: {}",
                    error.localizedDescription()
                )));
            }
        }
    );

    pub fn find(done: Done) {
        // Without a bundle there is no name to ask for permission with.
        if NSBundle::mainBundle().bundleIdentifier().is_none() {
            return done(Err(
                "Only the Mac app can ask for your location, not the bare program.".into(),
            ));
        }
        let delegate = Delegate::alloc().set_ivars(done);
        let delegate: Retained<Delegate> = unsafe { msg_send![super(delegate), init] };
        let manager = unsafe { CLLocationManager::new() };
        unsafe {
            manager.setDesiredAccuracy(3000.0);
            manager.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        }
        RUNNING.set(Some((manager, delegate)));
    }
}

#[cfg(windows)]
mod system {
    use windows::Devices::Geolocation::{GeolocationAccessStatus, Geolocator};

    use super::Point;

    pub fn find() -> Result<Point, String> {
        let failed = |e: windows::core::Error| {
            format!(
                "Slop Meter couldn't find your location: {}.",
                e.message().trim_end_matches('.')
            )
        };
        let access = Geolocator::RequestAccessAsync()
            .and_then(|request| request.get())
            .map_err(failed)?;
        if access != GeolocationAccessStatus::Allowed {
            return Err("Slop Meter isn't allowed to use your location. You can allow it in Settings, under Privacy & security, Location, for desktop apps.".into());
        }
        let position = Geolocator::new()
            .and_then(|locator| locator.GetGeopositionAsync()?.get())
            .and_then(|found| found.Coordinate()?.Point()?.Position())
            .map_err(failed)?;
        Ok(Point::new(position.Latitude, position.Longitude))
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod system {
    use std::time::Duration;

    use gtk::gio::{BusType, Cancellable, DBusCallFlags, DBusConnection, bus_get_sync};
    use gtk::glib::{self, Variant, variant::ObjectPath};
    use gtk::prelude::*;

    use super::Point;

    const SERVICE: &str = "org.freedesktop.GeoClue2";
    const CLIENT: &str = "org.freedesktop.GeoClue2.Client";
    /// GeoClue's level for "city".
    const ACCURACY: u32 = 4;
    const TRIES: u32 = 60;

    pub fn find() -> Result<Point, String> {
        ask_geoclue().map_err(|e| {
            format!(
                "Slop Meter couldn't get your location from GeoClue, the location service: {e}."
            )
        })
    }

    fn ask_geoclue() -> Result<Point, String> {
        let bus = bus_get_sync(BusType::System, None::<&Cancellable>).map_err(text)?;
        let manager = "/org/freedesktop/GeoClue2/Manager";
        let reply = call(
            &bus,
            manager,
            "org.freedesktop.GeoClue2.Manager",
            "GetClient",
            None,
        )?;
        let client = path(&reply.child_value(0)).ok_or("unexpected answer")?;
        set(&bus, &client, "DesktopId", "slop-meter".to_variant())?;
        set(
            &bus,
            &client,
            "RequestedAccuracyLevel",
            ACCURACY.to_variant(),
        )?;
        call(&bus, &client, CLIENT, "Start", None)?;
        let found = wait_for_location(&bus, &client);
        let _ = call(&bus, &client, CLIENT, "Stop", None);
        found
    }

    /// The client's location is "/" until there is one.
    fn wait_for_location(bus: &DBusConnection, client: &str) -> Result<Point, String> {
        for _ in 0..TRIES {
            let location = path(&property(bus, client, CLIENT, "Location")?);
            if let Some(location) = location.filter(|l| l != "/") {
                let degrees = |name| {
                    property(bus, &location, "org.freedesktop.GeoClue2.Location", name)?
                        .get::<f64>()
                        .ok_or("unexpected answer".to_string())
                };
                return Ok(Point::new(degrees("Latitude")?, degrees("Longitude")?));
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        Err("no location found".into())
    }

    fn property(bus: &DBusConnection, at: &str, of: &str, name: &str) -> Result<Variant, String> {
        let reply = call(
            bus,
            at,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some((of, name).to_variant()),
        )?;
        reply
            .child_value(0)
            .as_variant()
            .ok_or("unexpected answer".into())
    }

    fn set(bus: &DBusConnection, client: &str, name: &str, value: Variant) -> Result<(), String> {
        let args = (CLIENT, name, value).to_variant();
        call(
            bus,
            client,
            "org.freedesktop.DBus.Properties",
            "Set",
            Some(args),
        )
        .map(drop)
    }

    fn call(
        bus: &DBusConnection,
        at: &str,
        interface: &str,
        method: &str,
        args: Option<Variant>,
    ) -> Result<Variant, String> {
        bus.call_sync(
            Some(SERVICE),
            at,
            interface,
            method,
            args.as_ref(),
            None,
            DBusCallFlags::ALLOW_INTERACTIVE_AUTHORIZATION,
            -1,
            None::<&Cancellable>,
        )
        .map_err(text)
    }

    fn path(value: &Variant) -> Option<String> {
        value.get::<ObjectPath>().map(|p| p.as_str().to_string())
    }

    /// Without the error's D-Bus name in front.
    fn text(e: glib::Error) -> String {
        let message = e.message();
        let remote = message.strip_prefix("GDBus.Error:");
        let words = remote
            .and_then(|m| m.split_once(": "))
            .map(|(_, words)| words);
        words.unwrap_or(message).to_string()
    }
}
