use h2_support::prelude::*;

#[test]
fn data_frame_without_padding_length_is_a_protocol_error() {
    h2_support::run(async {
        let mut codec = raw_codec! {
            read => [
                // Padded DATA frame with an empty payload: no pad-length byte.
                0, 0, 0, 0x0, 0x8, 0, 0, 0, 1,
            ];
        };

        let err = poll_err!(codec);
        assert!(matches!(
            err,
            h2::proto::Error::GoAway(_, Reason::PROTOCOL_ERROR, _)
        ));
    });
}

#[test]
fn data_frame_padding_length_beyond_payload_is_a_protocol_error() {
    h2_support::run(async {
        let mut codec = raw_codec! {
            read => [
                // Padded DATA frame whose pad length (5) exceeds the one-byte payload.
                0, 0, 1, 0x0, 0x8, 0, 0, 0, 1,
                5,
            ];
        };

        let err = poll_err!(codec);
        assert!(matches!(
            err,
            h2::proto::Error::GoAway(_, Reason::PROTOCOL_ERROR, _)
        ));
    });
}

#[test]
fn connection_window_update_overflow_sends_go_away() {
    h2_support::run(async {
        h2_support::trace_init!();
        let (io, mut srv) = mock::new();

        let srv = async move {
            let settings = srv.assert_client_handshake().await;
            assert_default_settings!(settings);
            srv.recv_frame(
                frames::headers(1)
                    .request("GET", "https://http2.akamai.com/")
                    .eos(),
            )
            .await;
            // Connection window is 65535; this increment overflows 2^31 - 1.
            srv.send_frame(frames::window_update(0, 2_147_483_647)).await;
            srv.recv_frame(frames::go_away(0).flow_control()).await;
        };

        let h2 = async move {
            let (mut client, h2) = client::handshake(io).await.unwrap();
            let request = Request::builder()
                .method(Method::GET)
                .uri("https://http2.akamai.com/")
                .body(())
                .unwrap();
            let req = async move {
                let err = client
                    .send_request(request, true)
                    .unwrap()
                    .0
                    .await
                    .expect_err("overflow must fail the connection");
                assert!(err.is_go_away());
                assert_eq!(err.reason(), Some(Reason::FLOW_CONTROL_ERROR));
            };
            let conn = async move {
                let err = h2.await.expect_err("overflow must fail the connection");
                assert!(err.is_go_away());
                assert_eq!(err.reason(), Some(Reason::FLOW_CONTROL_ERROR));
            };
            join(conn, req).await;
        };
        join(srv, h2).await;
    });
}

#[test]
fn received_stream_reset_releases_reserved_capacity_to_another_stream() {
    h2_support::run(async {
        h2_support::trace_init!();
        let (io, mut srv) = mock::new();
        let window_size = frame::DEFAULT_INITIAL_WINDOW_SIZE as usize;

        let srv = async move {
            let settings = srv.assert_client_handshake().await;
            assert_default_settings!(settings);
            srv.recv_frame(
                frames::headers(1).request("POST", "https://http2.akamai.com/"),
            )
            .await;
            srv.recv_frame(
                frames::headers(3).request("POST", "https://http2.akamai.com/"),
            )
            .await;
            // The peer resets stream 1 while its reserved capacity is unused.
            srv.send_frame(frames::reset(1).cancel()).await;
            srv.recv_frame(frames::data(3, &b"hello"[..]).eos()).await;
            srv.send_frame(frames::headers(3).response(200).eos()).await;
        };

        let h2 = async move {
            let (mut client, mut h2) = client::handshake(io).await.unwrap();
            let request = Request::builder()
                .method(Method::POST)
                .uri("https://http2.akamai.com/")
                .body(())
                .unwrap();
            let (resp1, mut s1) = client.send_request(request, false).unwrap();
            s1.reserve_capacity(window_size);
            let _s1 = h2
                .drive(util::wait_for_capacity(s1, window_size))
                .await;

            let request = Request::builder()
                .method(Method::POST)
                .uri("https://http2.akamai.com/")
                .body(())
                .unwrap();
            let (resp2, mut s2) = client.send_request(request, false).unwrap();
            s2.reserve_capacity(5);
            assert_eq!(s2.capacity(), 0);

            let mut s2 = h2.drive(util::wait_for_capacity(s2, 5)).await;
            s2.send_data("hello".into(), true).unwrap();

            let err = h2
                .drive(resp1)
                .await
                .expect_err("the reset stream has no response");
            assert!(err.is_reset());
            assert_eq!(err.reason(), Some(Reason::CANCEL));
            let response = h2.drive(resp2).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        };
        join(srv, h2).await;
    });
}

#[test]
fn release_capacity_expands_window_across_threshold() {
    h2_support::run(async {
        h2_support::trace_init!();
        let payload = vec![0u8; 16_384];
        let (io, mut srv) = mock::new();


        let srv = async move {
            let settings = srv.assert_client_handshake().await;
            assert_default_settings!(settings);
            srv.recv_frame(
                frames::headers(1)
                    .request("GET", "https://http2.akamai.com/")
                    .eos(),
            )
            .await;
            srv.send_frame(frames::headers(1).response(200)).await;
            srv.send_frame(frames::data(1, &payload[..])).await;
            srv.send_frame(frames::data(1, &payload[..])).await;
            // Consumed window is 65535 - 32768 = 32767, so half is 16383 and
            // releasing one frame (16384) reaches the threshold.
            srv.recv_frame(frames::window_update(0, 16_384)).await;
            srv.recv_frame(frames::window_update(1, 16_384)).await;
            srv.send_frame(frames::data(1, &payload[..]).eos()).await;
        };

        let h2 = async move {
            let (mut client, h2) = client::handshake(io).await.unwrap();
            let request = Request::builder()
                .method(Method::GET)
                .uri("https://http2.akamai.com/")
                .body(())
                .unwrap();
            let req = async move {
                let resp = client.send_request(request, true).unwrap().0.await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let mut body = resp.into_parts().1;
                let buf = body.data().await.unwrap().unwrap();
                assert_eq!(buf.len(), 16_384);
                body.flow_control().release_capacity(buf.len()).unwrap();
                let buf = body.data().await.unwrap().unwrap();
                assert_eq!(buf.len(), 16_384);
                let buf = body.data().await.unwrap().unwrap();
                assert_eq!(buf.len(), 16_384);
                assert!(body.data().await.is_none());
            };
            join(async move { h2.await.unwrap() }, req).await;
        };
        join(srv, h2).await;
    });
}

#[test]
fn release_capacity_calls_coalesce_into_one_window_update() {
    h2_support::run(async {
        h2_support::trace_init!();
        let payload = vec![0u8; 16_384];
        let (io, mut srv) = mock::new();

        let srv = async move {
            let settings = srv.assert_client_handshake().await;
            assert_default_settings!(settings);
            srv.recv_frame(
                frames::headers(1)
                    .request("GET", "https://http2.akamai.com/")
                    .eos(),
            )
            .await;
            srv.send_frame(frames::headers(1).response(200)).await;
            srv.send_frame(frames::data(1, &payload[..])).await;
            srv.send_frame(frames::data(1, &payload[..])).await;
            // Three releases (8000 + 8000 + 384 = 16384) cross the threshold
            // once and produce a single update carrying the combined amount.
            srv.recv_frame(frames::window_update(0, 16_384)).await;
            srv.recv_frame(frames::window_update(1, 16_384)).await;
            srv.send_frame(frames::data(1, &payload[..]).eos()).await;
        };

        let h2 = async move {
            let (mut client, h2) = client::handshake(io).await.unwrap();
            let request = Request::builder()
                .method(Method::GET)
                .uri("https://http2.akamai.com/")
                .body(())
                .unwrap();
            let req = async move {
                let resp = client.send_request(request, true).unwrap().0.await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let mut body = resp.into_parts().1;
                let _first = body.data().await.unwrap().unwrap();
                let _second = body.data().await.unwrap().unwrap();
                body.flow_control().release_capacity(8000).unwrap();
                body.flow_control().release_capacity(8000).unwrap();
                body.flow_control().release_capacity(384).unwrap();
                let _third = body.data().await.unwrap().unwrap();
                assert!(body.data().await.is_none());
            };
            join(async move { h2.await.unwrap() }, req).await;
        };
        join(srv, h2).await;
    });
}

#[test]
fn http1_version_request_preserves_host_header_without_authority() {
    h2_support::run(async {
        h2_support::trace_init!();
        let (io, mut srv) = mock::new();

        let srv = async move {
            let settings = srv.assert_client_handshake().await;
            assert_default_settings!(settings);
            srv.recv_frame(
                frames::headers(1)
                    .request("GET", "/resource")
                    .scheme("http")
                    .field("host", "example.com")
                    .eos(),
            )
            .await;
            srv.send_frame(frames::headers(1).response(200).eos()).await;
        };

        let h2 = async move {
            let (mut client, mut h2) = client::handshake(io).await.unwrap();
            let request = Request::builder()
                .version(Version::HTTP_11)
                .method(Method::GET)
                .uri("/resource")
                .header("host", "example.com")
                .body(())
                .unwrap();
            let response = h2
                .drive(client.send_request(request, true).unwrap().0)
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        };
        join(srv, h2).await;
    });
}
