<?php

return [
    'id' => 'viewctx',
    'basePath' => dirname(__DIR__),
    'components' => [
        'request' => ['cookieValidationKey' => 'test-key'],
        'view' => [
            'class' => 'app\components\View',
        ],
    ],
];
