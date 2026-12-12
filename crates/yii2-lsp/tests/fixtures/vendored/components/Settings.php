<?php

namespace app\components;

use yii\base\Component;

class Settings extends Component
{
    /** @var int Cache lifetime in seconds */
    public $ttl = 0;

    public function setPrefix(string $prefix)
    {
    }
}
