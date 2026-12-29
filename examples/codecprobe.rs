use libwebrtc::prelude::*;
use libwebrtc::MediaType;
use libwebrtc::rtp_sender::VideoEncoderBackend;
fn main() {
    let f = PeerConnectionFactory::default();
    let r: Vec<String> = f.get_rtp_receiver_capabilities(MediaType::Video).codecs.iter().map(|c| format!("{} {}", c.mime_type, c.sdp_fmtp_line.clone().unwrap_or_default())).collect();
    println!("receive:\n  {}", r.join("\n  "));
    println!("backends: {:?}", VideoEncoderBackend::list_available().into_iter().collect::<Vec<_>>());
    println!("preencoded codecs: {:?}", f.video_encoder_codecs(VideoEncoderBackend::PreEncoded));
}
