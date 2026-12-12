<?php

namespace app\models;

use yii\base\Model;

class Profile extends Model
{
    public $name;

    public function rules()
    {
        return [
            ['name', 'string', 'max' => 32, 'on' => 'create'],
        ];
    }
}
