import 'package:flutter_hbb/models/session_speed_test.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('measures received traffic and preserves a transient RTT spike', () {
    final test = SessionSpeedTest();
    for (var i = 0; i < 8; i++) {
      test.recordVideo('1000.00kB/s', 54);
      test.recordDelay('23');
    }
    expect(test.mbps, closeTo(8.192, 0.001));
    expect(test.fps, 54);
    expect(test.advice, contains('Keep'));
    test.recordDelay('180');
    test.recordDelay('21');
    expect(test.peakRtt, 180);
    expect(test.advice, contains('latency'));
  });

  test('distinguishes missing samples and a nearly static picture', () {
    final test = SessionSpeedTest();
    test.recordDelay('20');
    expect(test.advice, contains('Insufficient'));
    for (var i = 0; i < 8; i++) {
      test.recordVideo('2.00kB/s', 1);
    }
    expect(test.advice, contains('Scroll'));
  });
}
