<?php

use app\components\Settings;

return [
    'id' => 'vendored',
    'basePath' => dirname(__DIR__),
    'components' => [
        'settings' => [
            'class' => Settings::class,
            'ttl' => 60,
            'prefix' => 'app_',
            'tll' => 1,
            'on change' => function () {},
        ],
    ],
];
