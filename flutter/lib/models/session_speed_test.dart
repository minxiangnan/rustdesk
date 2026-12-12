/// Measures the current remote session using the receiver's one-second counters
/// and independent RTT reports. The receive rate includes session overhead.
class SessionSpeedTest {
  double _sumKiB = 0;
  int _seconds = 0;
  int _frames = 0;
  int _videoSeconds = 0;
  int _belowTargetSeconds = 0;
  int peakRtt = 0;

  void recordDelay(String raw) {
    final delay = int.tryParse(raw);
    if (delay != null && delay > peakRtt) peakRtt = delay;
  }

  void recordVideo(dynamic rate, dynamic value) {
    if (rate is! String || !rate.endsWith('kB/s')) return;
    final kib = double.tryParse(rate.substring(0, rate.length - 4));
    if (kib == null || !kib.isFinite || kib < 0) return;
    _sumKiB += kib;
    _seconds++;
    if (value is int && value >= 0) {
      _frames += value;
      _videoSeconds++;
      if (value < 45) _belowTargetSeconds++;
    }
  }

  double get mbps => _seconds == 0 ? 0 : _sumKiB / _seconds * 8192 / 1e6;
  double get fps => _videoSeconds == 0 ? 0 : _frames / _videoSeconds;

  int get videoSamples => _videoSeconds;
  int get belowTargetSamples => _belowTargetSeconds;

  String get advice {
    if (_seconds < 3 || _videoSeconds < 3 || peakRtt == 0) {
      return 'Insufficient samples. Test again on one active display.';
    }
    if (fps < 5 && mbps < 0.5) return 'Scroll the remote desktop and test again.';
    if (peakRtt >= 60) return 'Lower the remote resolution and test the latency again.';
    if (belowTargetSamples > 0) return 'Try automatic codec selection and a lower remote resolution.';
    return 'Keep the current resolution and codec.';
  }
}
