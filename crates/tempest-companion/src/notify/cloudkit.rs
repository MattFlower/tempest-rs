//! Notifications through the user's own iCloud: a record in their private
//! database, which the phone's subscription turns into a push.
//!
//! CloudKit ends a process that uses it without being signed for it, so
//! [`CloudKit::open`] asks macOS what this one was signed with first, and
//! there is no other way to make one.

use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use objc2::AllocAnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_cloud_kit::{
    CKAccountStatus, CKContainer, CKDatabase, CKErrorDomain, CKErrorRetryAfterKey,
    CKModifyRecordZonesOperation, CKModifyRecordsOperation, CKOperation, CKOperationConfiguration,
    CKPartialErrorsByItemIDKey, CKRecord, CKRecordID, CKRecordValue, CKRecordZone, CKRecordZoneID,
};
use objc2_core_foundation::{CFArray, CFString, CFType};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSQualityOfService, NSString};
use objc2_security::SecTask;

use super::deliver::{CALL_WITHIN, Deliver, Parcel, Trouble};
use crate::api::NotificationsUnavailable as Why;

const CONTAINER: &str = "iCloud.net.gotempest.Mobile";
/// The zone all of the user's Macs write to.
const ZONE: &str = "tempest";
/// The record type, and its two fields: all there is in production, and
/// nothing can be taken away from it.
const RECORD: &str = "Notice";
const SEALED: &str = "sealed";
const THREAD: &str = "thread";

/// Whether this program is signed for the container.
fn is_entitled() -> bool {
    let has = |entitlement: &'static str, wanted: &str| {
        // SAFETY: no allocator is the default one, and no error is asked for.
        let value = unsafe {
            SecTask::from_self(None).and_then(|task| {
                task.value_for_entitlement(
                    &CFString::from_static_str(entitlement),
                    std::ptr::null_mut(),
                )
            })
        };
        let Some(list) = value.and_then(|value| value.downcast::<CFArray>().ok()) else {
            return false;
        };
        // SAFETY: a list in the entitlements holds property list objects.
        let list: &CFArray<CFType> = unsafe { list.cast_unchecked() };
        list.iter().any(|item| {
            item.downcast_ref::<CFString>().is_some_and(|item| item.to_string() == wanted)
        })
    };
    has("com.apple.developer.icloud-services", "CloudKit")
        && has("com.apple.developer.icloud-container-identifiers", CONTAINER)
}

/// An error of CloudKit's, out of its block.
#[derive(Clone, Debug)]
struct Failed {
    /// CloudKit's own code; `None` for an error of something under it.
    code: Option<isize>,
    message: String,
    again_in: Option<Duration>,
}

impl Failed {
    /// What `error` says; `None` if there is none.
    ///
    /// # Safety
    /// `error` is null or a live error.
    unsafe fn of(error: *mut NSError) -> Option<Failed> {
        // SAFETY: as promised.
        let error = unsafe { error.as_ref() }?;
        let failed = Failed::read(error);
        // Of several items some failed: with one item, that is the error.
        if failed.code == Some(2) {
            // SAFETY: a constant of CloudKit's.
            let key = unsafe { CKPartialErrorsByItemIDKey };
            let items = error.userInfo().objectForKey(key);
            let items = items.and_then(|items| items.downcast::<NSDictionary>().ok());
            let errors = items.map(|items| items.allValues()).into_iter().flatten();
            let worst = errors
                .filter_map(|item| item.downcast::<NSError>().ok())
                .map(|item| Failed::read(&item))
                // 22: nothing wrong with it but that another failed.
                .max_by_key(|item| item.code != Some(22));
            return worst.or(Some(failed));
        }
        Some(failed)
    }

    fn read(error: &NSError) -> Failed {
        // SAFETY: constants of CloudKit's.
        let (domain, retry) = unsafe { (CKErrorDomain, CKErrorRetryAfterKey) };
        let after = error.userInfo().objectForKey(retry);
        let after = after.and_then(|after| after.downcast::<NSNumber>().ok());
        Failed {
            code: (*error.domain() == *domain).then(|| error.code()),
            message: error.localizedDescription().to_string(),
            again_in: after
                .map(|after| after.as_f64())
                .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                .map(|seconds| Duration::from_secs_f64(seconds.min(86_400.0))),
        }
    }

    fn trouble(self) -> Trouble {
        let why = match self.code {
            Some(9) => Why::NoAccount,
            Some(36) => Why::AccountNeedsAttention,
            Some(32) => Why::Restricted,
            // Anything else that would be no better the next time: bad
            // container, no entitlement, no permission, invalid, rejected,
            // too old, constraint, bad database, storage full, too large.
            Some(5 | 8 | 10 | 12 | 15 | 18 | 19 | 24 | 25 | 27) => Why::Refused,
            _ => Why::Unreachable,
        };
        Trouble { why, message: self.message, again_in: self.again_in }
    }
}

fn no_answer() -> Trouble {
    Trouble::new(Why::Unreachable, "iCloud did not answer")
}

pub struct CloudKit {
    container: Retained<CKContainer>,
    database: Retained<CKDatabase>,
    zone: Retained<CKRecordZoneID>,
}

// SAFETY: CKContainer and CKDatabase may be used from any thread (Apple's
// own operations do), and a CKRecordZoneID never changes.
unsafe impl Send for CloudKit {}
// SAFETY: the same.
unsafe impl Sync for CloudKit {}

impl CloudKit {
    /// `None` in a build that is not signed for it.
    pub fn open() -> Option<CloudKit> {
        if !is_entitled() {
            return None;
        }
        autoreleasepool(|_| {
            // SAFETY: plain calls with valid arguments, in a process that
            // may make them.
            unsafe {
                let name = NSString::from_str(CONTAINER);
                let container = CKContainer::containerWithIdentifier(&name);
                let database = container.privateCloudDatabase();
                let zone = zone(ZONE).zoneID();
                Some(CloudKit { container, database, zone })
            }
        })
    }

    /// Have an operation done, within the time a call may take.
    ///
    /// # Safety
    /// `operation` must send what came of it to `answer` when it is over.
    unsafe fn run(
        &self,
        operation: &CKOperation,
        add: impl FnOnce(&CKDatabase),
        answer: &mpsc::Receiver<Option<Failed>>,
    ) -> Result<(), Option<Failed>> {
        // SAFETY: plain calls with valid arguments.
        unsafe {
            let how = CKOperationConfiguration::new();
            how.setTimeoutIntervalForRequest(CALL_WITHIN.as_secs_f64());
            how.setTimeoutIntervalForResource(CALL_WITHIN.as_secs_f64());
            how.setQualityOfService(NSQualityOfService::UserInitiated);
            operation.setConfiguration(Some(&how));
        }
        add(&self.database);
        match answer.recv_timeout(CALL_WITHIN) {
            Ok(None) => Ok(()),
            Ok(failed) => Err(failed),
            Err(_) => {
                // So that it does not happen later, after what comes next.
                operation.cancel();
                Err(None)
            }
        }
    }

    fn modify(
        &self,
        save: Option<&CKRecord>,
        delete: Option<&CKRecordID>,
    ) -> Result<(), Option<Failed>> {
        let (tell, answer) = mpsc::channel();
        let done = RcBlock::new(
            move |_: *mut NSArray<CKRecord>, _: *mut NSArray<CKRecordID>, error: *mut NSError| {
                // SAFETY: CloudKit gives null or an error.
                let _ = tell.send(unsafe { Failed::of(error) });
            },
        );
        // SAFETY: plain calls with valid arguments; `done` answers.
        unsafe {
            let operation = CKModifyRecordsOperation::initWithRecordsToSave_recordIDsToDelete(
                CKModifyRecordsOperation::alloc(),
                save.map(|record| NSArray::from_slice(&[record])).as_deref(),
                delete.map(|id| NSArray::from_slice(&[id])).as_deref(),
            );
            operation.setModifyRecordsCompletionBlock(Some(&done));
            self.run(&operation, |database| database.addOperation(&operation), &answer)
        }
    }

    fn make_zones(&self, names: &[&str]) -> Result<(), Trouble> {
        let (tell, answer) = mpsc::channel();
        let done = RcBlock::new(
            move |_: *mut NSArray<CKRecordZone>,
                  _: *mut NSArray<CKRecordZoneID>,
                  error: *mut NSError| {
                // SAFETY: CloudKit gives null or an error.
                let _ = tell.send(unsafe { Failed::of(error) });
            },
        );
        let zones: Vec<_> = names.iter().map(|name| zone(name)).collect();
        // SAFETY: plain calls with valid arguments; `done` answers.
        let result = unsafe {
            let operation =
                CKModifyRecordZonesOperation::initWithRecordZonesToSave_recordZoneIDsToDelete(
                    CKModifyRecordZonesOperation::alloc(),
                    Some(&NSArray::from_retained_slice(&zones)),
                    None,
                );
            operation.setModifyRecordZonesCompletionBlock(Some(&done));
            self.run(&operation, |database| database.addOperation(&operation), &answer)
        };
        result.map_err(|failed| failed.map_or_else(no_answer, Failed::trouble))
    }

    fn record_id(&self, name: &str) -> Retained<CKRecordID> {
        // SAFETY: a plain call; the name is ASCII and short.
        unsafe {
            CKRecordID::initWithRecordName_zoneID(
                CKRecordID::alloc(),
                &NSString::from_str(name),
                &self.zone,
            )
        }
    }

    fn save(&self, parcel: &Parcel) -> Result<(), Option<Failed>> {
        // SAFETY: plain calls with valid arguments; strings are values a
        // record can hold.
        let record = unsafe {
            let record = CKRecord::initWithRecordType_recordID(
                CKRecord::alloc(),
                &NSString::from_str(RECORD),
                &self.record_id(&parcel.id),
            );
            for (field, value) in [(SEALED, &parcel.sealed), (THREAD, &parcel.thread)] {
                let value = NSString::from_str(value);
                let value: &ProtocolObject<dyn CKRecordValue> = ProtocolObject::from_ref(&*value);
                record.setObject_forKey(Some(value), &NSString::from_str(field));
            }
            record
        };
        self.modify(Some(&record), None)
    }
}

fn zone(name: &str) -> Retained<CKRecordZone> {
    // SAFETY: a plain call; the name is ASCII and short.
    unsafe { CKRecordZone::initWithZoneName(CKRecordZone::alloc(), &NSString::from_str(name)) }
}

impl Deliver for CloudKit {
    fn check(&self) -> Result<(), Trouble> {
        autoreleasepool(|_| {
            let (tell, answer) = mpsc::channel();
            let done = RcBlock::new(move |status: CKAccountStatus, error: *mut NSError| {
                // SAFETY: CloudKit gives null or an error.
                let _ = tell.send((status, unsafe { Failed::of(error) }));
            });
            // SAFETY: a plain call; the block may be called on any thread.
            unsafe { self.container.accountStatusWithCompletionHandler(&done) };
            let trouble = |why, message: &str| Err(Trouble::new(why, message));
            match answer.recv_timeout(CALL_WITHIN) {
                Ok((CKAccountStatus::Available, _)) => Ok(()),
                Ok((CKAccountStatus::NoAccount, _)) => {
                    trouble(Why::NoAccount, "This Mac is not signed in to iCloud")
                }
                Ok((CKAccountStatus::Restricted, _)) => {
                    trouble(Why::Restricted, "This Mac is not allowed to use iCloud")
                }
                Ok((CKAccountStatus::TemporarilyUnavailable, _)) => trouble(
                    Why::AccountNeedsAttention,
                    "iCloud needs something first: look in System Settings on the Mac",
                ),
                Ok((_, failed)) => Err(failed.map_or_else(no_answer, Failed::trouble)),
                Err(_) => Err(no_answer()),
            }
        })
    }

    fn prepare(&self, marker: &str) -> Result<(), Trouble> {
        autoreleasepool(|_| self.make_zones(&[ZONE, marker]))
    }

    fn send(&self, parcel: &Parcel) -> Result<(), Trouble> {
        autoreleasepool(|_| {
            let mut saved = self.save(parcel);
            // The zone is gone, as after "Delete data" in iCloud's settings.
            if matches!(&saved, Err(Some(Failed { code: Some(26 | 28), .. }))) {
                self.make_zones(&[ZONE])?;
                saved = self.save(parcel);
            }
            match saved {
                // 14: it is there already, from a try whose answer was lost.
                Ok(()) | Err(Some(Failed { code: Some(14), .. })) => Ok(()),
                Err(failed) => Err(failed.map_or_else(no_answer, Failed::trouble)),
            }
        })
    }

    fn withdraw(&self, id: &str) -> Result<(), Trouble> {
        autoreleasepool(|_| match self.modify(None, Some(&self.record_id(id))) {
            // 11: no such record. 26, 28: no zone for it to be in.
            Ok(()) | Err(Some(Failed { code: Some(11 | 26 | 28), .. })) => Ok(()),
            Err(failed) => Err(failed.map_or_else(no_answer, Failed::trouble)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Asked of CloudKit, this test's process would be ended.
    #[test]
    fn a_program_that_is_not_signed_for_icloud_never_touches_it() {
        assert!(!is_entitled());
        assert!(CloudKit::open().is_none());
    }

    fn failed(code: Option<isize>) -> Why {
        Failed { code, message: String::new(), again_in: None }.trouble().why
    }

    #[test]
    fn what_icloud_says_is_told_in_kinds_a_phone_has_words_for() {
        assert_eq!(failed(Some(9)), Why::NoAccount);
        assert_eq!(failed(Some(36)), Why::AccountNeedsAttention);
        assert_eq!(failed(Some(32)), Why::Restricted);
        assert_eq!(failed(Some(25)), Why::Refused);
        for passing in [Some(3), Some(4), Some(6), Some(7), Some(23), Some(34), Some(99), None] {
            assert_eq!(failed(passing), Why::Unreachable, "{passing:?}");
        }
    }

    #[test]
    fn an_error_is_read_out_of_the_one_around_it() {
        use objc2::runtime::AnyObject;
        // SAFETY: constants, and dictionaries of the types they ask for.
        unsafe {
            let wait = NSNumber::new_f64(7.0);
            let info = NSDictionary::<NSString, AnyObject>::from_slices(
                &[CKErrorRetryAfterKey],
                &[AsRef::<AnyObject>::as_ref(&*wait)],
            );
            let inner = NSError::errorWithDomain_code_userInfo(CKErrorDomain, 7, Some(&info));
            let item = NSString::from_str("record");
            let items = NSDictionary::<NSString, NSError>::from_slices(&[&*item], &[&*inner]);
            let info = NSDictionary::<NSString, AnyObject>::from_slices(
                &[CKPartialErrorsByItemIDKey],
                &[AsRef::<AnyObject>::as_ref(&*items)],
            );
            let outer = NSError::errorWithDomain_code_userInfo(CKErrorDomain, 2, Some(&info));
            let read = Failed::of(Retained::as_ptr(&outer).cast_mut()).unwrap();
            assert_eq!((read.code, read.again_in), (Some(7), Some(Duration::from_secs(7))));
            assert!(Failed::of(std::ptr::null_mut()).is_none());
            let other = NSError::errorWithDomain_code_userInfo(&item, 9, None);
            assert_eq!(Failed::read(&other).code, None, "not CloudKit's 9");
        }
    }
}
