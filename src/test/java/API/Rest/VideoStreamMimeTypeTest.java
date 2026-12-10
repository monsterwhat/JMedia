package API.Rest;

import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.*;

/**
 * The player always requests {@code /api/video/stream/{id}.mp4}. These tests
 * pin the raw-file decision and the Content-Type used for it: Chromium treats
 * the legacy {@code video/x-m4v} / {@code video/quicktime} names as
 * H.264/AAC-only, so HEVC or AV1 in an M4V/MOV file must be advertised as
 * {@code video/mp4} instead.
 */
class VideoStreamMimeTypeTest {

    @Test
    void isoBaseMediaIsServedAsMp4() {
        assertEquals("video/mp4", VideoStreamResource.getStreamMimeType("movie.mp4"));
        assertEquals("video/mp4", VideoStreamResource.getStreamMimeType("Archer.S01E02.m4v"));
        assertEquals("video/mp4", VideoStreamResource.getStreamMimeType("movie.MOV"));
    }

    @Test
    void nonIsoContainerKeepsItsOwnTypeWhenDirectlyServed() {
        assertEquals("video/webm", VideoStreamResource.getStreamMimeType("clip.webm"));
        assertEquals("video/mp4", VideoStreamResource.getStreamMimeType(null));
    }

    @Test
    void onlyBrowserDemuxableContainersTakeTheRawPath() {
        assertTrue(VideoStreamResource.isDirectPlayableContainer("movie.mp4"));
        assertTrue(VideoStreamResource.isDirectPlayableContainer("episode.m4v"));
        assertTrue(VideoStreamResource.isDirectPlayableContainer("movie.mov"));

        assertFalse(VideoStreamResource.isDirectPlayableContainer("movie.mkv"));
        assertFalse(VideoStreamResource.isDirectPlayableContainer("movie.avi"));
        assertFalse(VideoStreamResource.isDirectPlayableContainer("movie.wmv"));
        assertFalse(VideoStreamResource.isDirectPlayableContainer("movie.flv"));
        assertFalse(VideoStreamResource.isDirectPlayableContainer(null));
    }
}
