// META: script=/common/utils.js

'use strict';

async function waitForStashedBody(id) {
  const url = `/beacon/resources/content-type-and-body.py?cmd=get&id=${id}`;
  for (let i = 0; i < 30; ++i) {
    const response = await fetch(url);
    if (response.ok) {
      return await response.text();
    }
    await new Promise(resolve => step_timeout(resolve, 100));
  }
  assert_unreached('Timed out waiting for beacon payload');
}

promise_test(async () => {
  const id = token();
  const url = `/beacon/resources/content-type-and-body.py?cmd=put&id=${id}`;
  const blob = new Blob(['hello world'], {type: 'text/plain'}).slice();
  const textPromise = blob.text();
  assert_true(navigator.sendBeacon(url, blob), 'sendBeacon should succeed');

  assert_equals(await textPromise, 'hello world');
  assert_equals(await waitForStashedBody(id), ': hello world');
}, 'sendBeacon() with a full sliced Blob after reading it');

promise_test(async () => {
  const id = token();
  const url = `/beacon/resources/content-type-and-body.py?cmd=put&id=${id}`;
  const blob = new Blob(['hello world'], {type: 'text/plain'}).slice(6, 11, 'text/plain');
  const textPromise = blob.text();
  assert_true(navigator.sendBeacon(url, blob), 'sendBeacon should succeed');

  assert_equals(await textPromise, 'world');
  assert_equals(await waitForStashedBody(id), 'text/plain: world');
}, 'sendBeacon() with a partial sliced Blob with content-type after reading it');
