use std::{mem::size_of_val, ptr, slice};

use skmix_core::MediaError;
use windows::{
    core::{GUID, PCWSTR},
    Win32::{
        Devices::{
            DeviceAndDriverInstallation::{
                CM_Get_DevNode_PropertyW, CM_Get_Device_Interface_PropertyW, CM_Locate_DevNodeW,
                CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS,
            },
            Properties::{
                DEVPKEY_Device_ContainerId, DEVPKEY_Device_InstanceId, DEVPROPTYPE,
                DEVPROP_TYPE_GUID, DEVPROP_TYPE_STRING,
            },
        },
        Media::MediaFoundation::{
            IMFActivate, MFEnumDeviceSources, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
            MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
        },
        System::Com::CoTaskMemFree,
    },
};

use super::{attributes, audio::Endpoint, unavailable, CaptureDevice};

pub(super) fn sources() -> Result<Vec<IMFActivate>, MediaError> {
    let store = attributes()?;
    let mut array = ptr::null_mut();
    let mut count = 0;
    // SAFETY: MF is started and both outputs are writable. MF returns one
    // owned activation per entry in a task-allocator array, possibly empty.
    unsafe {
        store
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .map_err(unavailable)?;
        MFEnumDeviceSources(&store, &raw mut array, &raw mut count).map_err(unavailable)?;
    }
    if array.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: All count slots belong to us. Move each reference out exactly
    // once before releasing the pointer array itself, even when count is zero.
    let devices = unsafe {
        let items = slice::from_raw_parts_mut(array, count as usize);
        let devices = items.iter_mut().filter_map(Option::take).collect();
        CoTaskMemFree(Some(array.cast()));
        devices
    };
    Ok(devices)
}

fn string(source: &IMFActivate, key: &GUID) -> Result<String, MediaError> {
    // SAFETY: The reported UTF-16 length excludes the NUL. GetString accepts a
    // bounded writable slice and cannot retain the pointers beyond this call.
    let mut text = unsafe {
        let count = source.GetStringLength(key).map_err(unavailable)?;
        let mut text = vec![0_u16; count as usize + 1];
        source
            .GetString(key, &mut text, None)
            .map_err(unavailable)?;
        text
    };
    text.pop();
    Ok(String::from_utf16_lossy(&text))
}

fn container(id: &str) -> Option<GUID> {
    // Resolve the camera's interface to a devnode, then match the container
    // GUID shared by all functions of the same physical USB composite device.
    let link: Vec<_> = id.encode_utf16().chain([0]).collect();
    let mut instance = [0_u16; 512];
    let mut size = u32::try_from(size_of_val(&instance)).ok()?;
    let mut kind = DEVPROPTYPE::default();
    let mut node = 0;
    let mut guid = GUID::zeroed();
    // SAFETY: Both strings are local and NUL-terminated. CM writes only the
    // supplied byte capacities. Check the property type before each use.
    unsafe {
        if CM_Get_Device_Interface_PropertyW(
            PCWSTR(link.as_ptr()),
            &DEVPKEY_Device_InstanceId,
            &raw mut kind,
            Some(instance.as_mut_ptr().cast()),
            &raw mut size,
            0,
        ) != CR_SUCCESS
            || kind != DEVPROP_TYPE_STRING
            || !instance.contains(&0)
        {
            return None;
        }
        if CM_Locate_DevNodeW(
            &raw mut node,
            PCWSTR(instance.as_ptr()),
            CM_LOCATE_DEVNODE_NORMAL,
        ) != CR_SUCCESS
        {
            return None;
        }
        size = u32::try_from(size_of_val(&guid)).ok()?;
        if CM_Get_DevNode_PropertyW(
            node,
            &DEVPKEY_Device_ContainerId,
            &raw mut kind,
            Some((&raw mut guid).cast()),
            &raw mut size,
            0,
        ) != CR_SUCCESS
            || kind != DEVPROP_TYPE_GUID
            || guid == GUID::zeroed()
            // The common system container cannot identify a paired device.
            || guid == GUID::from_u128(0x0000_0000_0000_0000_ffff_ffff_ffff_ffff)
        {
            return None;
        }
    }
    Some(guid)
}

pub(super) fn describe(
    source: &IMFActivate,
    endpoints: &[Endpoint],
) -> Result<CaptureDevice, MediaError> {
    let name = string(source, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)?;
    let id = string(
        source,
        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
    )?;
    let guid = container(&id);
    let mut matching = endpoints
        .iter()
        .filter(|e| guid.is_some() && e.container == guid);
    let audio = if let Some(first) = matching.next() {
        matching.next().is_none().then_some(first)
    } else {
        // Some drivers omit ContainerId. Only opt in on a unique name match.
        let key = name.to_lowercase();
        let mut by_name = endpoints.iter().filter(|e| {
            let audio = e.name.to_lowercase();
            (guid.is_none() || e.container.is_none())
                && (audio == key || (key.len() >= 4 && audio.contains(&format!("({key})"))))
        });
        by_name.next().filter(|_| by_name.next().is_none())
    };
    Ok(CaptureDevice {
        id,
        name,
        audio_device_name: audio.map(|endpoint| endpoint.name.clone()),
        audio_device_id: audio.map(|endpoint| endpoint.id.clone()),
    })
}
