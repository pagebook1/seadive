use std::sync::Mutex;

use block2::RcBlock;
use objc2::rc::autoreleasepool;
use objc2::runtime::Bool;
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
use objc2_speech::{SFSpeechRecognizer, SFSpeechRecognizerAuthorizationStatus};

use crate::speech::{recv_oneshot_timeout, run_blocking, PERMISSION_TIMEOUT};
use crate::Perm;

fn map_av_status(status: AVAuthorizationStatus) -> Perm {
    match status {
        AVAuthorizationStatus::Authorized => Perm::Granted,
        AVAuthorizationStatus::NotDetermined => Perm::NotDetermined,
        AVAuthorizationStatus::Denied | AVAuthorizationStatus::Restricted => Perm::Denied,
        _ => Perm::Denied,
    }
}

fn map_speech_status(status: SFSpeechRecognizerAuthorizationStatus) -> Perm {
    match status {
        SFSpeechRecognizerAuthorizationStatus::Authorized => Perm::Granted,
        SFSpeechRecognizerAuthorizationStatus::NotDetermined => Perm::NotDetermined,
        SFSpeechRecognizerAuthorizationStatus::Denied
        | SFSpeechRecognizerAuthorizationStatus::Restricted => Perm::Denied,
        _ => Perm::Denied,
    }
}

pub fn mic_permission() -> Perm {
    autoreleasepool(|_| {
        // SAFETY: `AVMediaTypeAudio` is a read-only framework constant and
        // `authorizationStatusForMediaType:` is a thread-safe class method.
        unsafe {
            let Some(media_type) = AVMediaTypeAudio else {
                return Perm::Denied;
            };
            let status = AVCaptureDevice::authorizationStatusForMediaType(media_type);
            map_av_status(status)
        }
    })
}

pub fn request_mic() -> Perm {
    match mic_permission() {
        Perm::Granted => return Perm::Granted,
        Perm::Denied => return Perm::Denied,
        Perm::NotDetermined => {}
    }

    run_blocking(|| {
        autoreleasepool(|_| {
            // SAFETY: `AVMediaTypeAudio` is a framework constant; `RcBlock` keeps the completion
            // handler alive until AVFoundation releases it after invocation.
            unsafe {
                let Some(media_type) = AVMediaTypeAudio else {
                    return Perm::Denied;
                };
                let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
                let tx = Mutex::new(Some(tx));

                let block = RcBlock::new(move |granted: Bool| {
                    if let Ok(mut guard) = tx.lock() {
                        if let Some(sender) = guard.take() {
                            let _ = sender.send(granted.as_bool());
                        }
                    }
                });

                AVCaptureDevice::requestAccessForMediaType_completionHandler(media_type, &block);

                match recv_oneshot_timeout(rx, PERMISSION_TIMEOUT) {
                    Ok(true) => Perm::Granted,
                    _ => Perm::Denied,
                }
            }
        })
    })
}

pub fn speech_permission() -> Perm {
    autoreleasepool(|_| {
        // SAFETY: `SFSpeechRecognizer::authorizationStatus` is a thread-safe class method.
        unsafe { map_speech_status(SFSpeechRecognizer::authorizationStatus()) }
    })
}

pub fn request_speech() -> Perm {
    match speech_permission() {
        Perm::Granted => return Perm::Granted,
        Perm::Denied => return Perm::Denied,
        Perm::NotDetermined => {}
    }

    run_blocking(|| {
        autoreleasepool(|_| {
            // SAFETY: `RcBlock` keeps the completion handler alive until the Speech framework
            // releases it after invoking the authorization callback.
            unsafe {
                let (tx, rx) = tokio::sync::oneshot::channel::<Perm>();
                let tx = Mutex::new(Some(tx));

                let block = RcBlock::new(move |status: SFSpeechRecognizerAuthorizationStatus| {
                    if let Ok(mut guard) = tx.lock() {
                        if let Some(sender) = guard.take() {
                            let _ = sender.send(map_speech_status(status));
                        }
                    }
                });

                SFSpeechRecognizer::requestAuthorization(&block);

                recv_oneshot_timeout(rx, PERMISSION_TIMEOUT).unwrap_or(Perm::Denied)
            }
        })
    })
}
